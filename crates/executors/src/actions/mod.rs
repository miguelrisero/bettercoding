use std::{path::Path, sync::Arc};

use async_trait::async_trait;
use enum_dispatch::enum_dispatch;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::{
    actions::{
        coding_agent_follow_up::CodingAgentFollowUpRequest,
        coding_agent_initial::CodingAgentInitialRequest, review::ReviewRequest,
        script::ScriptRequest,
    },
    approvals::ExecutorApprovalService,
    env::ExecutionEnv,
    executors::{BaseCodingAgent, ExecutorError, SpawnedChild},
};
pub mod coding_agent_follow_up;
pub mod coding_agent_initial;
pub mod review;
pub mod script;

pub use review::RepoReviewContext;

#[enum_dispatch]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS)]
#[serde(tag = "type")]
pub enum ExecutorActionType {
    CodingAgentInitialRequest,
    CodingAgentFollowUpRequest,
    ScriptRequest,
    ReviewRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct ExecutorAction {
    pub typ: ExecutorActionType,
    pub next_action: Option<Box<ExecutorAction>>,
}

impl ExecutorAction {
    pub fn new(typ: ExecutorActionType, next_action: Option<Box<ExecutorAction>>) -> Self {
        Self { typ, next_action }
    }
    pub fn append_action(mut self, action: ExecutorAction) -> Self {
        if let Some(next) = self.next_action {
            self.next_action = Some(Box::new(next.append_action(action)));
        } else {
            self.next_action = Some(Box::new(action));
        }
        self
    }

    pub fn typ(&self) -> &ExecutorActionType {
        &self.typ
    }

    pub fn next_action(&self) -> Option<&ExecutorAction> {
        self.next_action.as_deref()
    }

    #[cfg(target_os = "linux")]
    pub fn claude_resume_id(&self) -> Option<&str> {
        match self.typ() {
            #[cfg(not(feature = "qa-mode"))]
            ExecutorActionType::CodingAgentFollowUpRequest(request)
                if request.base_executor() == BaseCodingAgent::ClaudeCode =>
            {
                Some(&request.session_id)
            }
            ExecutorActionType::ReviewRequest(request)
                if request.base_executor() == BaseCodingAgent::ClaudeCode =>
            {
                request.session_id.as_deref()
            }
            _ => None,
        }
    }

    pub async fn spawn_with_budget(
        &self,
        current_dir: &Path,
        approvals: Arc<dyn ExecutorApprovalService>,
        env: &ExecutionEnv,
        budget: std::time::Duration,
        inventory_hint: Option<std::path::PathBuf>,
        start_cancel: Option<crate::executors::CancellationToken>,
    ) -> Result<SpawnedChild, ExecutorError> {
        #[cfg(target_os = "linux")]
        if self.claude_resume_id().is_some() {
            let mut env = env.clone();
            env.claude_resume_budget = Some(budget);
            env.claude_inventory_hint = inventory_hint;
            env.claude_start_cancel = start_cancel;
            #[cfg(test)]
            if let Some((claude, _)) = &env.claude_fixture
                && let ExecutorActionType::CodingAgentFollowUpRequest(request) = self.typ()
            {
                use crate::executors::StandardCodingAgentExecutor;
                return claude
                    .spawn_follow_up(
                        &request.effective_dir(current_dir),
                        &request.prompt,
                        &request.session_id,
                        request.reset_to_message_id.as_deref(),
                        &env,
                    )
                    .await;
            }
            return self.spawn(current_dir, approvals, &env).await;
        }
        let _ = (inventory_hint, start_cancel);
        tokio::time::timeout(budget, self.spawn(current_dir, approvals, env))
            .await
            .map_err(|_| ExecutorError::LaunchTimeout)?
    }

    pub fn base_executor(&self) -> Option<BaseCodingAgent> {
        match self.typ() {
            ExecutorActionType::CodingAgentInitialRequest(request) => Some(request.base_executor()),
            ExecutorActionType::CodingAgentFollowUpRequest(request) => {
                Some(request.base_executor())
            }
            ExecutorActionType::ReviewRequest(request) => Some(request.base_executor()),
            ExecutorActionType::ScriptRequest(_) => None,
        }
    }
}

#[async_trait]
#[enum_dispatch(ExecutorActionType)]
pub trait Executable {
    async fn spawn(
        &self,
        current_dir: &Path,
        approvals: Arc<dyn ExecutorApprovalService>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError>;
}

#[async_trait]
impl Executable for ExecutorAction {
    async fn spawn(
        &self,
        current_dir: &Path,
        approvals: Arc<dyn ExecutorApprovalService>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        self.typ.spawn(current_dir, approvals, env).await
    }
}
