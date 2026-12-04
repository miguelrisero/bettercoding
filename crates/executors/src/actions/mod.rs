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
        let mut env = env.clone();
        env.start_cancel = start_cancel;
        if self
            .base_executor()
            .is_some_and(BaseCodingAgent::requires_verified_cli_identity)
        {
            env.track_launch_attempt();
        }
        env.check_start_cancel()
            .map_err(|error| env.startup_error(error))?;
        #[cfg(target_os = "linux")]
        if self.claude_resume_id().is_some() {
            env.claude_resume_budget = Some(budget);
            env.claude_inventory_hint = inventory_hint;
            return self.spawn(current_dir, approvals, &env).await;
        }
        let _ = inventory_hint;
        let launch = tokio::time::timeout(budget, self.spawn(current_dir, approvals, &env));
        let result = if self
            .base_executor()
            .is_some_and(BaseCodingAgent::requires_verified_cli_identity)
            && let Some(cancel) = &env.start_cancel
        {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Ok(Err(ExecutorError::StartCancelled)),
                result = launch => result,
            }
        } else {
            launch.await
        };
        result
            .unwrap_or(Err(ExecutorError::LaunchTimeout))
            .map_err(|error| env.startup_error(error))
    }

    pub fn validate_prompt(&self) -> Result<(), ExecutorError> {
        match self.typ() {
            ExecutorActionType::CodingAgentInitialRequest(request) => {
                request.base_executor().validate_prompt(&request.prompt)
            }
            ExecutorActionType::CodingAgentFollowUpRequest(request) => {
                request.base_executor().validate_prompt(&request.prompt)
            }
            ExecutorActionType::ReviewRequest(request) => {
                request.base_executor().validate_prompt(&request.prompt)
            }
            ExecutorActionType::ScriptRequest(_) => Ok(()),
        }
    }

    pub fn with_resolved_model(mut self) -> Self {
        let config = match &mut self.typ {
            ExecutorActionType::CodingAgentInitialRequest(request) => &mut request.executor_config,
            ExecutorActionType::CodingAgentFollowUpRequest(request) => &mut request.executor_config,
            _ => return self,
        };
        if config.model_id.is_none()
            && let Some(agent) =
                crate::profile::ExecutorConfigs::get_cached().get_coding_agent(&config.profile_id())
        {
            use crate::executors::StandardCodingAgentExecutor;
            config.model_id = agent.get_preset_options().model_id;
        }
        self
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
