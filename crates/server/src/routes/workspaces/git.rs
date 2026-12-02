use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use axum::{
    Extension, Json, Router,
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Json as ResponseJson},
    routing::{get, post},
};
use db::models::{
    merge::{Merge, MergeStatus, PrMerge, PullRequestInfo},
    repo::{Repo, RepoError},
    workspace::Workspace,
    workspace_repo::WorkspaceRepo,
};
use deployment::Deployment;
use git::{ConflictOp, GitCliError, GitServiceError};
use serde::{Deserialize, Serialize};
use services::services::{container::ContainerService, diff_stream, remote_sync};
use ts_rs::TS;
use utils::response::ApiResponse;
use uuid::Uuid;

use super::{
    files::relay_markers,
    streams::{DiffStreamQuery, stream_workspace_diff_ws},
};
use crate::{DeploymentImpl, error::ApiError, middleware::signed_ws::SignedWsUpgrade};

#[derive(Debug, Deserialize, Serialize, TS)]
pub struct RebaseWorkspaceRequest {
    pub repo_id: Uuid,
    pub old_base_branch: Option<String>,
    pub new_base_branch: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, TS)]
pub struct AbortConflictsRequest {
    pub repo_id: Uuid,
}

#[derive(Debug, Deserialize, Serialize, TS)]
pub struct ContinueRebaseRequest {
    pub repo_id: Uuid,
}

#[derive(Debug, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(tag = "type", rename_all = "snake_case")]
pub enum GitOperationError {
    MergeConflicts {
        message: String,
        op: ConflictOp,
        conflicted_files: Vec<String>,
        target_branch: String,
    },
    RebaseInProgress,
}

#[derive(Debug, Deserialize, Serialize, TS)]
pub struct MergeWorkspaceRequest {
    pub repo_id: Uuid,
}

#[derive(Debug, Deserialize, Serialize, TS)]
pub struct PushWorkspaceRequest {
    pub repo_id: Uuid,
}

#[derive(Debug, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(tag = "type", rename_all = "snake_case")]
pub enum PushError {
    ForcePushRequired,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct BranchStatus {
    pub commits_behind: Option<usize>,
    pub commits_ahead: Option<usize>,
    pub has_uncommitted_changes: Option<bool>,
    pub head_oid: Option<String>,
    pub uncommitted_count: Option<usize>,
    pub untracked_count: Option<usize>,
    pub target_branch_name: String,
    pub remote_commits_behind: Option<usize>,
    pub remote_commits_ahead: Option<usize>,
    pub merges: Vec<Merge>,
    pub is_rebase_in_progress: bool,
    pub conflict_op: Option<ConflictOp>,
    pub conflicted_files: Vec<String>,
    pub is_target_remote: bool,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct RepoBranchStatus {
    pub repo_id: Uuid,
    pub repo_name: String,
    #[serde(flatten)]
    pub status: BranchStatus,
}

#[derive(Deserialize, Debug, TS)]
pub struct ChangeTargetBranchRequest {
    pub repo_id: Uuid,
    pub new_target_branch: String,
}

#[derive(Serialize, Debug, TS)]
pub struct ChangeTargetBranchResponse {
    pub repo_id: Uuid,
    pub new_target_branch: String,
    pub status: (usize, usize),
}

#[derive(Deserialize, Debug, TS)]
pub struct RenameBranchRequest {
    pub new_branch_name: String,
}

#[derive(Serialize, Debug, TS)]
pub struct RenameBranchResponse {
    pub branch: String,
}

#[derive(Debug, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(tag = "type", rename_all = "snake_case")]
pub enum RenameBranchError {
    EmptyBranchName,
    InvalidBranchNameFormat,
    OpenPullRequest,
    BranchAlreadyExists { repo_name: String },
    RebaseInProgress { repo_name: String },
    RenameFailed { repo_name: String, message: String },
}

pub fn router() -> Router<DeploymentImpl> {
    Router::new()
        .route("/status", get(get_workspace_branch_status))
        .route("/diff/ws", get(stream_diff_ws))
        .route("/merge", post(merge_workspace))
        .route("/push", post(push_workspace_branch))
        .route("/push/force", post(force_push_workspace_branch))
        .route("/rebase", post(rebase_workspace))
        .route("/rebase/continue", post(continue_workspace_rebase))
        .route("/conflicts/abort", post(abort_workspace_conflicts))
        .route("/target-branch", axum::routing::put(change_target_branch))
        .route("/branch", axum::routing::put(rename_branch))
}

async fn resolve_workspace_identifier(
    deployment: &DeploymentImpl,
    local_workspace_id: Uuid,
) -> String {
    if let Ok(client) = deployment.remote_client()
        && let Ok(remote_ws) = client.get_workspace_by_local_id(local_workspace_id).await
        && let Some(issue_id) = remote_ws.issue_id
        && let Ok(issue) = client.get_issue(issue_id).await
    {
        if !issue.simple_id.is_empty() {
            return issue.simple_id;
        }
        return issue_id.to_string();
    }
    local_workspace_id.to_string()
}

#[axum::debug_handler]
pub async fn stream_diff_ws(
    ws: SignedWsUpgrade,
    query: axum::extract::Query<DiffStreamQuery>,
    workspace: Extension<Workspace>,
    deployment: State<DeploymentImpl>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let (tunnel, webrtc) = relay_markers(&headers);
    stream_workspace_diff_ws(ws, query, workspace, deployment, tunnel || webrtc).await
}

#[axum::debug_handler]
pub async fn merge_workspace(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<MergeWorkspaceRequest>,
) -> Result<ResponseJson<ApiResponse<()>>, ApiError> {
    let pool = &deployment.db().pool;

    let workspace_repo =
        WorkspaceRepo::find_by_workspace_and_repo_id(pool, workspace.id, request.repo_id)
            .await?
            .ok_or(RepoError::NotFound)?;

    let repo = Repo::find_by_id(pool, workspace_repo.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    let merges = Merge::find_by_workspace_and_repo_id(pool, workspace.id, request.repo_id).await?;
    let has_open_pr = merges
        .iter()
        .any(|m| matches!(m, Merge::Pr(pr) if matches!(pr.pr_info.status, MergeStatus::Open)));
    if has_open_pr {
        return Err(ApiError::BadRequest(
            "Cannot merge directly when a pull request is open for this repository.".to_string(),
        ));
    }

    let is_target_remote = deployment
        .git()
        .is_remote_branch(&repo.path, &workspace_repo.target_branch)?;
    if is_target_remote {
        return Err(ApiError::BadRequest(
            "Cannot merge directly into a remote branch. Please create a pull request instead."
                .to_string(),
        ));
    }

    let container_ref = deployment
        .container()
        .ensure_container_exists(&workspace)
        .await?;
    let workspace_path = Path::new(&container_ref);
    let worktree_path = workspace_path.join(repo.name);

    let workspace_label = workspace.name.as_deref().unwrap_or(&workspace.branch);
    let workspace_id = resolve_workspace_identifier(&deployment, workspace.id).await;
    let commit_message = format!("{} (bettercoding {})", workspace_label, workspace_id);

    let merge_commit_id = deployment.git().merge_changes(
        &repo.path,
        &worktree_path,
        &workspace.branch,
        &workspace_repo.target_branch,
        &commit_message,
    )?;

    Merge::create_direct(
        pool,
        workspace.id,
        workspace_repo.repo_id,
        &workspace_repo.target_branch,
        &merge_commit_id,
    )
    .await?;

    if let Ok(client) = deployment.remote_client() {
        let workspace_id = workspace.id;
        tokio::spawn(async move {
            remote_sync::sync_local_workspace_merge_to_remote(&client, workspace_id).await;
        });
    }

    let auto_archive = deployment.config().read().await.auto_archive_on_merge;
    if auto_archive
        && !workspace.pinned
        && let Err(e) = deployment.container().archive_workspace(workspace.id).await
    {
        tracing::error!("Failed to archive workspace {}: {}", workspace.id, e);
    }

    deployment
        .track_if_analytics_allowed(
            "task_attempt_merged",
            serde_json::json!({
                "workspace_id": workspace.id.to_string(),
            }),
        )
        .await;

    Ok(ResponseJson(ApiResponse::success(())))
}

pub async fn push_workspace_branch(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<PushWorkspaceRequest>,
) -> Result<ResponseJson<ApiResponse<(), PushError>>, ApiError> {
    let pool = &deployment.db().pool;

    let workspace_repo =
        WorkspaceRepo::find_by_workspace_and_repo_id(pool, workspace.id, request.repo_id)
            .await?
            .ok_or(RepoError::NotFound)?;

    let repo = Repo::find_by_id(pool, workspace_repo.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    let container_ref = deployment
        .container()
        .ensure_container_exists(&workspace)
        .await?;
    let workspace_path = Path::new(&container_ref);
    let worktree_path = workspace_path.join(&repo.name);

    match deployment
        .git()
        .push_to_remote(&worktree_path, &workspace.branch, false)
    {
        Ok(_) => {
            if let Ok(client) = deployment.remote_client() {
                let pool = deployment.db().pool.clone();
                let git = deployment.git().clone();
                let mut ws = workspace.clone();
                ws.container_ref = Some(container_ref.clone());
                tokio::spawn(async move {
                    let stats = diff_stream::compute_diff_stats(&pool, &git, &ws).await;
                    remote_sync::sync_workspace_to_remote(
                        &client,
                        ws.id,
                        None,
                        None,
                        stats.as_ref(),
                    )
                    .await;
                });
            }
            Ok(ResponseJson(ApiResponse::success(())))
        }
        Err(GitServiceError::GitCLI(GitCliError::PushRejected(_))) => Ok(ResponseJson(
            ApiResponse::error_with_data(PushError::ForcePushRequired),
        )),
        Err(e) => Err(ApiError::GitService(e)),
    }
}

pub async fn force_push_workspace_branch(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<PushWorkspaceRequest>,
) -> Result<ResponseJson<ApiResponse<(), PushError>>, ApiError> {
    let pool = &deployment.db().pool;

    let workspace_repo =
        WorkspaceRepo::find_by_workspace_and_repo_id(pool, workspace.id, request.repo_id)
            .await?
            .ok_or(RepoError::NotFound)?;

    let repo = Repo::find_by_id(pool, workspace_repo.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    let container_ref = deployment
        .container()
        .ensure_container_exists(&workspace)
        .await?;
    let workspace_path = Path::new(&container_ref);
    let worktree_path = workspace_path.join(&repo.name);

    deployment
        .git()
        .push_to_remote(&worktree_path, &workspace.branch, true)?;

    if let Ok(client) = deployment.remote_client() {
        let pool = deployment.db().pool.clone();
        let git = deployment.git().clone();
        let mut ws = workspace.clone();
        ws.container_ref = Some(container_ref.clone());
        tokio::spawn(async move {
            let stats = diff_stream::compute_diff_stats(&pool, &git, &ws).await;
            remote_sync::sync_workspace_to_remote(&client, ws.id, None, None, stats.as_ref()).await;
        });
    }

    Ok(ResponseJson(ApiResponse::success(())))
}

pub async fn get_workspace_branch_status(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
) -> Result<ResponseJson<ApiResponse<Vec<RepoBranchStatus>>>, ApiError> {
    let pool = &deployment.db().pool;

    let repositories = WorkspaceRepo::find_repos_for_workspace(pool, workspace.id).await?;
    let workspace_repos = WorkspaceRepo::find_by_workspace_id(pool, workspace.id).await?;
    let target_branches: HashMap<_, _> = workspace_repos
        .iter()
        .map(|wr| (wr.repo_id, wr.target_branch.clone()))
        .collect();

    let container_ref = deployment
        .container()
        .ensure_container_exists(&workspace)
        .await?;
    let workspace_dir = PathBuf::from(&container_ref);

    let all_merges = Merge::find_by_workspace_id(pool, workspace.id).await?;
    let merges_by_repo: HashMap<Uuid, Vec<Merge>> =
        all_merges
            .into_iter()
            .fold(HashMap::new(), |mut acc, merge| {
                let repo_id = match &merge {
                    Merge::Direct(dm) => dm.repo_id,
                    Merge::Pr(pm) => pm.repo_id,
                };
                acc.entry(repo_id).or_insert_with(Vec::new).push(merge);
                acc
            });

    let mut results = Vec::with_capacity(repositories.len());

    for repo in repositories {
        let Some(target_branch) = target_branches.get(&repo.id).cloned() else {
            continue;
        };

        let repo_merges = merges_by_repo.get(&repo.id).cloned().unwrap_or_default();
        let worktree_path = workspace_dir.join(&repo.name);

        let head_oid = deployment
            .git()
            .get_head_info(&worktree_path)
            .ok()
            .map(|h| h.oid);

        let (is_rebase_in_progress, conflicted_files, conflict_op) = {
            let in_rebase = deployment
                .git()
                .is_rebase_in_progress(&worktree_path)
                .unwrap_or(false);
            let conflicts = deployment
                .git()
                .get_conflicted_files(&worktree_path)
                .unwrap_or_default();
            let op = if conflicts.is_empty() {
                None
            } else {
                deployment
                    .git()
                    .detect_conflict_op(&worktree_path)
                    .unwrap_or(None)
            };
            (in_rebase, conflicts, op)
        };

        let (uncommitted_count, untracked_count) =
            match deployment.git().get_worktree_change_counts(&worktree_path) {
                Ok((a, b)) => (Some(a), Some(b)),
                Err(_) => (None, None),
            };

        let has_uncommitted_changes = uncommitted_count.map(|c| c > 0);

        let is_target_remote = deployment
            .git()
            .is_remote_branch(&repo.path, &target_branch)?;

        let (commits_ahead, commits_behind) = if is_target_remote {
            let (ahead, behind) = deployment.git().get_remote_branch_status(
                &repo.path,
                &workspace.branch,
                Some(&target_branch),
            )?;
            (Some(ahead), Some(behind))
        } else {
            let (a, b) = deployment.git().get_branch_status(
                &repo.path,
                &workspace.branch,
                &target_branch,
            )?;
            (Some(a), Some(b))
        };

        let (remote_ahead, remote_behind) = if let Some(Merge::Pr(PrMerge {
            pr_info:
                PullRequestInfo {
                    status: MergeStatus::Open,
                    ..
                },
            ..
        })) = repo_merges.first()
        {
            match deployment
                .git()
                .get_remote_branch_status(&repo.path, &workspace.branch, None)
            {
                Ok((ahead, behind)) => (Some(ahead), Some(behind)),
                Err(_) => (None, None),
            }
        } else {
            (None, None)
        };

        results.push(RepoBranchStatus {
            repo_id: repo.id,
            repo_name: repo.name,
            status: BranchStatus {
                commits_ahead,
                commits_behind,
                has_uncommitted_changes,
                head_oid,
                uncommitted_count,
                untracked_count,
                remote_commits_ahead: remote_ahead,
                remote_commits_behind: remote_behind,
                merges: repo_merges,
                target_branch_name: target_branch,
                is_rebase_in_progress,
                conflict_op,
                conflicted_files,
                is_target_remote,
            },
        });
    }

    Ok(ResponseJson(ApiResponse::success(results)))
}

#[axum::debug_handler]
pub async fn change_target_branch(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<ChangeTargetBranchRequest>,
) -> Result<ResponseJson<ApiResponse<ChangeTargetBranchResponse>>, ApiError> {
    let repo_id = payload.repo_id;
    let new_target_branch = payload.new_target_branch;
    let pool = &deployment.db().pool;

    let repo = Repo::find_by_id(pool, repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    if !deployment
        .git()
        .check_branch_exists(&repo.path, &new_target_branch)?
    {
        return Ok(ResponseJson(ApiResponse::error(
            format!(
                "Branch '{}' does not exist in repository '{}'",
                new_target_branch, repo.name
            )
            .as_str(),
        )));
    };

    WorkspaceRepo::update_target_branch(pool, workspace.id, repo_id, &new_target_branch).await?;

    let status =
        deployment
            .git()
            .get_branch_status(&repo.path, &workspace.branch, &new_target_branch)?;

    deployment
        .track_if_analytics_allowed(
            "task_attempt_target_branch_changed",
            serde_json::json!({
                "repo_id": repo_id.to_string(),
                "workspace_id": workspace.id.to_string(),
            }),
        )
        .await;

    Ok(ResponseJson(ApiResponse::success(
        ChangeTargetBranchResponse {
            repo_id,
            new_target_branch,
            status,
        },
    )))
}

#[axum::debug_handler]
pub async fn rename_branch(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<RenameBranchRequest>,
) -> Result<ResponseJson<ApiResponse<RenameBranchResponse, RenameBranchError>>, ApiError> {
    let new_branch_name = payload.new_branch_name.trim().to_string();

    match rename_workspace_branch(&deployment, &workspace, &new_branch_name, false).await {
        Ok(updated_children_count) => {
            deployment
                .track_if_analytics_allowed(
                    "task_attempt_branch_renamed",
                    serde_json::json!({
                        "updated_children": updated_children_count,
                    }),
                )
                .await;
            Ok(ResponseJson(ApiResponse::success(RenameBranchResponse {
                branch: new_branch_name,
            })))
        }
        Err(e) => Ok(ResponseJson(ApiResponse::error_with_data(e))),
    }
}

/// Rename a workspace's git branch across all of its repos and persist it.
/// Shared by the manual `PUT /branch` endpoint and the async Haiku title/branch
/// task — the manual path proves this is safe while an agent is running, since
/// it only moves refs + HEAD and never touches the working tree.
///
/// All-or-nothing across the per-repo git renames + the parent branch row: it
/// rolls the git renames back if a repo rename or the DB write fails, so git and
/// the DB never diverge. Re-pointing child workspaces is best-effort (logged, not
/// rolled back) since the rename has already committed by then.
///
/// With `cas` set (the async generated rename), the DB write is a compare-and-set
/// against the original branch, so a manual rename that landed in the meantime is
/// never clobbered. Returns the number of child workspaces re-pointed.
pub(crate) async fn rename_workspace_branch(
    deployment: &DeploymentImpl,
    workspace: &Workspace,
    new_branch_name: &str,
    cas: bool,
) -> Result<u64, RenameBranchError> {
    let new_branch_name = new_branch_name.trim();

    if new_branch_name.is_empty() {
        return Err(RenameBranchError::EmptyBranchName);
    }
    if !deployment.git().is_branch_name_valid(new_branch_name) {
        return Err(RenameBranchError::InvalidBranchNameFormat);
    }
    if new_branch_name == workspace.branch {
        return Ok(0);
    }

    let pool = &deployment.db().pool;
    // Infra/DB failures surface as RenameFailed (the FE renders the message);
    // there's no separate transport for them, and they are rare.
    let infra = |e: String| RenameBranchError::RenameFailed {
        repo_name: "workspace".to_string(),
        message: e,
    };

    let merges = Merge::find_by_workspace_id(pool, workspace.id)
        .await
        .map_err(|e| infra(e.to_string()))?;
    let has_open_pr = merges.into_iter().any(|merge| {
        matches!(merge, Merge::Pr(pr_merge) if matches!(pr_merge.pr_info.status, MergeStatus::Open))
    });
    if has_open_pr {
        return Err(RenameBranchError::OpenPullRequest);
    }

    let repos = WorkspaceRepo::find_repos_for_workspace(pool, workspace.id)
        .await
        .map_err(|e| infra(e.to_string()))?;
    let container_ref = deployment
        .container()
        .ensure_container_exists(workspace)
        .await
        .map_err(|e| infra(e.to_string()))?;
    let workspace_dir = PathBuf::from(&container_ref);

    for repo in &repos {
        let worktree_path = workspace_dir.join(&repo.name);

        if deployment
            .git()
            .check_branch_exists(&repo.path, new_branch_name)
            .map_err(|e| infra(e.to_string()))?
        {
            return Err(RenameBranchError::BranchAlreadyExists {
                repo_name: repo.name.clone(),
            });
        }
        if deployment
            .git()
            .is_rebase_in_progress(&worktree_path)
            .map_err(|e| infra(e.to_string()))?
        {
            return Err(RenameBranchError::RebaseInProgress {
                repo_name: repo.name.clone(),
            });
        }
    }

    let old_branch = workspace.branch.clone();
    let mut renamed_repos: Vec<&Repo> = Vec::new();

    for repo in &repos {
        let worktree_path = workspace_dir.join(&repo.name);

        match deployment.git().rename_local_branch(
            &worktree_path,
            &workspace.branch,
            new_branch_name,
        ) {
            Ok(()) => renamed_repos.push(repo),
            Err(e) => {
                rollback_branch_renames(
                    deployment,
                    &workspace_dir,
                    &renamed_repos,
                    new_branch_name,
                    &old_branch,
                )
                .await;
                return Err(RenameBranchError::RenameFailed {
                    repo_name: repo.name.clone(),
                    message: e.to_string(),
                });
            }
        }
    }

    // Persist the new branch. For the async generated rename (`cas`), this is a
    // compare-and-set against the original branch so a manual rename that landed
    // in the window isn't clobbered. Undo the git renames if the write fails or
    // the CAS misses, so git and the DB never diverge.
    let persisted = if cas {
        db::models::workspace::Workspace::update_branch_name_if_unchanged(
            pool,
            workspace.id,
            new_branch_name,
            &old_branch,
        )
        .await
        .map_err(|e| infra(e.to_string()))
    } else {
        db::models::workspace::Workspace::update_branch_name(pool, workspace.id, new_branch_name)
            .await
            .map(|()| true)
            .map_err(|e| infra(e.to_string()))
    };
    match persisted {
        Ok(true) => {}
        Ok(false) => {
            // Branch changed concurrently (e.g. a manual rename won) — undo ours.
            rollback_branch_renames(
                deployment,
                &workspace_dir,
                &renamed_repos,
                new_branch_name,
                &old_branch,
            )
            .await;
            return Err(RenameBranchError::RenameFailed {
                repo_name: "workspace".to_string(),
                message: "branch changed concurrently".to_string(),
            });
        }
        Err(e) => {
            rollback_branch_renames(
                deployment,
                &workspace_dir,
                &renamed_repos,
                new_branch_name,
                &old_branch,
            )
            .await;
            return Err(e);
        }
    }

    // Best-effort: the parent rename (git + DB) has already committed, so failing
    // to re-point child workspaces must NOT fail the rename or roll it back —
    // just log it. (The all-or-nothing guarantee covers the git renames + parent
    // branch row, not this downstream child update.)
    let updated_children_count =
        match WorkspaceRepo::update_target_branch_for_children_of_workspace(
            pool,
            workspace.id,
            &old_branch,
            new_branch_name,
        )
        .await
        {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(
                    "Renamed branch to '{}' but failed to re-point child workspaces: {}",
                    new_branch_name,
                    e
                );
                0
            }
        };

    if updated_children_count > 0 {
        tracing::info!(
            "Updated {} child workspaces to target new branch '{}'",
            updated_children_count,
            new_branch_name
        );
    }

    Ok(updated_children_count)
}

/// Best-effort rollback of already-renamed repos (`from` -> `to`) after a
/// partial failure, so a failed rename never leaves git half-renamed.
async fn rollback_branch_renames(
    deployment: &DeploymentImpl,
    workspace_dir: &Path,
    renamed_repos: &[&Repo],
    from: &str,
    to: &str,
) {
    for repo in renamed_repos {
        let path = workspace_dir.join(&repo.name);
        if let Err(e) = deployment.git().rename_local_branch(&path, from, to) {
            tracing::error!("Failed to rollback branch rename in '{}': {}", repo.name, e);
        }
    }
}

pub(crate) async fn rebase_workspace_core<F, T>(
    pool: &sqlx::SqlitePool,
    workspace_id: Uuid,
    repo_id: Uuid,
    old_base_branch: &str,
    new_base_branch: &str,
    rebase: F,
) -> Result<Result<T, GitServiceError>, sqlx::Error>
where
    F: FnOnce(&str, &str) -> Result<T, GitServiceError> + Send,
    T: Send,
{
    let rebase_result = rebase(new_base_branch, old_base_branch);

    if rebase_result.is_ok() {
        // A target-changing rebase that conflicts and is later completed by
        // continue_workspace_rebase deliberately leaves WorkspaceRepo::target_branch
        // at the old target. That value remains the direct-merge destination in
        // merge_workspace, create_pr's default PR base (workspaces/pr.rs), the
        // ahead/behind base in get_workspace_branch_status, and start_review's
        // fork-point base (sessions/review.rs). It also becomes the next rebase's
        // default old_base_branch in rebase_workspace and RebaseDialog's initial
        // target/upstream selection
        // (packages/web-core/src/shared/dialogs/command-bar/RebaseDialog.tsx).
        //
        // Unlike rename_workspace_branch, which uses rollback_branch_renames when its
        // DB write fails, this does not compensate: renames are trivially reversible,
        // while undoing a completed rebase would destroy work Git performed correctly
        // and risks conflicts of its own. The accepted divergence is direction-safe:
        // the database never claims a base Git did not reach, and it self-heals on the
        // next successful rebase or an explicit target change. The persist-on-continue
        // fix is listed in the PR #33 description's Follow-up section and tracked on
        // the run board.
        let target_update =
            WorkspaceRepo::update_target_branch(pool, workspace_id, repo_id, new_base_branch).await;
        if let Err(error) = &target_update {
            tracing::warn!(
                workspace_id = %workspace_id,
                repo_id = %repo_id,
                intended_target_branch = %new_base_branch,
                %error,
                "Git rebase succeeded but target branch persistence failed"
            );
        }
        target_update?;
    }

    Ok(rebase_result)
}

#[axum::debug_handler]
pub async fn rebase_workspace(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<RebaseWorkspaceRequest>,
) -> Result<ResponseJson<ApiResponse<(), GitOperationError>>, ApiError> {
    let pool = &deployment.db().pool;

    let workspace_repo =
        WorkspaceRepo::find_by_workspace_and_repo_id(pool, workspace.id, payload.repo_id)
            .await?
            .ok_or(RepoError::NotFound)?;

    let repo = Repo::find_by_id(pool, workspace_repo.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    let old_base_branch = payload
        .old_base_branch
        .unwrap_or_else(|| workspace_repo.target_branch.clone());
    let new_base_branch = payload
        .new_base_branch
        .unwrap_or_else(|| workspace_repo.target_branch.clone());

    match deployment
        .git()
        .check_branch_exists(&repo.path, &new_base_branch)?
    {
        true => {}
        false => {
            return Ok(ResponseJson(ApiResponse::error(
                format!(
                    "Branch '{}' does not exist in the repository",
                    new_base_branch
                )
                .as_str(),
            )));
        }
    }

    let container_ref = deployment
        .container()
        .ensure_container_exists(&workspace)
        .await?;
    let workspace_path = Path::new(&container_ref);
    let worktree_path = workspace_path.join(&repo.name);

    let result = rebase_workspace_core(
        pool,
        workspace.id,
        payload.repo_id,
        &old_base_branch,
        &new_base_branch,
        |new_base_branch, old_base_branch| {
            deployment.git().rebase_branch(
                &repo.path,
                &worktree_path,
                new_base_branch,
                old_base_branch,
                &workspace.branch.clone(),
            )
        },
    )
    .await?;
    if let Err(e) = result {
        return match e {
            GitServiceError::MergeConflicts {
                message,
                conflicted_files,
            } => Ok(ResponseJson(
                ApiResponse::<(), GitOperationError>::error_with_data(
                    GitOperationError::MergeConflicts {
                        message,
                        op: ConflictOp::Rebase,
                        conflicted_files,
                        target_branch: new_base_branch.clone(),
                    },
                ),
            )),
            GitServiceError::RebaseInProgress => Ok(ResponseJson(ApiResponse::<
                (),
                GitOperationError,
            >::error_with_data(
                GitOperationError::RebaseInProgress,
            ))),
            other => Err(ApiError::GitService(other)),
        };
    }

    deployment
        .track_if_analytics_allowed(
            "task_attempt_rebased",
            serde_json::json!({
                "workspace_id": workspace.id.to_string(),
                "repo_id": payload.repo_id.to_string(),
            }),
        )
        .await;

    Ok(ResponseJson(ApiResponse::success(())))
}

#[axum::debug_handler]
pub async fn abort_workspace_conflicts(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<AbortConflictsRequest>,
) -> Result<ResponseJson<ApiResponse<()>>, ApiError> {
    let pool = &deployment.db().pool;

    let repo = Repo::find_by_id(pool, payload.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    let container_ref = deployment
        .container()
        .ensure_container_exists(&workspace)
        .await?;
    let workspace_path = Path::new(&container_ref);
    let worktree_path = workspace_path.join(&repo.name);

    deployment.git().abort_conflicts(&worktree_path)?;

    Ok(ResponseJson(ApiResponse::success(())))
}

#[axum::debug_handler]
pub async fn continue_workspace_rebase(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<ContinueRebaseRequest>,
) -> Result<ResponseJson<ApiResponse<()>>, ApiError> {
    let pool = &deployment.db().pool;

    let repo = Repo::find_by_id(pool, payload.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    let container_ref = deployment
        .container()
        .ensure_container_exists(&workspace)
        .await?;
    let workspace_path = Path::new(&container_ref);
    let worktree_path = workspace_path.join(&repo.name);

    // This handler intentionally does not persist any target branch. See the comment
    // in rebase_workspace_core for the rationale and filed persist-on-continue
    // follow-up.
    deployment.git().continue_rebase(&worktree_path)?;

    Ok(ResponseJson(ApiResponse::success(())))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use db::{
        models::{
            repo::Repo,
            workspace::{CreateWorkspace, Workspace},
            workspace_repo::{CreateWorkspaceRepo, WorkspaceRepo},
        },
        run_migrations_for_tests,
    };
    use git::GitServiceError;
    use sqlx::{SqlitePool, sqlite::SqlitePoolOptions};
    use uuid::Uuid;

    use super::rebase_workspace_core;

    const OLD_TARGET: &str = "main";
    const NEW_TARGET: &str = "release";

    struct RebaseFixture {
        pool: SqlitePool,
        workspace_id: Uuid,
        repo_id: Uuid,
    }

    async fn rebase_fixture() -> RebaseFixture {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        run_migrations_for_tests(&pool).await.unwrap();

        let repo = Repo::find_or_create(
            &pool,
            Path::new("/virtual/rebase-persist-order-test"),
            "Rebase persist order test",
        )
        .await
        .unwrap();
        let workspace_id = Uuid::new_v4();
        Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "feature/test".to_string(),
                name: Some("Rebase persist order test".to_string()),
            },
            workspace_id,
        )
        .await
        .unwrap();
        WorkspaceRepo::create_many(
            &pool,
            workspace_id,
            &[CreateWorkspaceRepo {
                repo_id: repo.id,
                target_branch: OLD_TARGET.to_string(),
            }],
        )
        .await
        .unwrap();

        RebaseFixture {
            pool,
            workspace_id,
            repo_id: repo.id,
        }
    }

    async fn persisted_target_state(fixture: &RebaseFixture) -> (Vec<u8>, Vec<u8>) {
        sqlx::query_as::<_, (Vec<u8>, Vec<u8>)>(
            r#"SELECT CAST(target_branch AS BLOB), CAST(updated_at AS BLOB)
               FROM workspace_repos
               WHERE workspace_id = $1 AND repo_id = $2"#,
        )
        .bind(fixture.workspace_id)
        .bind(fixture.repo_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap()
    }

    async fn assert_failed_rebase_preserves_target(error: GitServiceError) -> GitServiceError {
        let fixture = rebase_fixture().await;
        let before = persisted_target_state(&fixture).await;

        let error = rebase_workspace_core(
            &fixture.pool,
            fixture.workspace_id,
            fixture.repo_id,
            OLD_TARGET,
            NEW_TARGET,
            move |new_base_branch, old_base_branch| {
                assert_eq!(new_base_branch, NEW_TARGET);
                assert_eq!(old_base_branch, OLD_TARGET);
                Err::<(), _>(error)
            },
        )
        .await
        .unwrap()
        .unwrap_err();

        let after = persisted_target_state(&fixture).await;
        assert_eq!(
            after, before,
            "a failed rebase must not change target_branch or updated_at"
        );

        error
    }

    #[tokio::test]
    async fn merge_conflicts_leave_rebase_target_unchanged() {
        let error = assert_failed_rebase_preserves_target(GitServiceError::MergeConflicts {
            message: "simulated conflict".to_string(),
            conflicted_files: vec!["src/lib.rs".to_string()],
        })
        .await;

        assert!(matches!(error, GitServiceError::MergeConflicts { .. }));
    }

    #[tokio::test]
    async fn rebase_in_progress_leaves_rebase_target_unchanged() {
        let error = assert_failed_rebase_preserves_target(GitServiceError::RebaseInProgress).await;

        assert!(matches!(error, GitServiceError::RebaseInProgress));
    }

    #[tokio::test]
    async fn generic_rebase_failure_leaves_rebase_target_unchanged() {
        let error = assert_failed_rebase_preserves_target(GitServiceError::InvalidRepository(
            "simulated failure".to_string(),
        ))
        .await;

        assert!(matches!(error, GitServiceError::InvalidRepository(_)));
    }

    #[tokio::test]
    async fn successful_rebase_persists_new_target() {
        let fixture = rebase_fixture().await;

        let result = rebase_workspace_core(
            &fixture.pool,
            fixture.workspace_id,
            fixture.repo_id,
            OLD_TARGET,
            NEW_TARGET,
            |new_base_branch, old_base_branch| {
                assert_eq!(new_base_branch, NEW_TARGET);
                assert_eq!(old_base_branch, OLD_TARGET);
                Ok(())
            },
        )
        .await
        .unwrap();

        assert!(result.is_ok());
        let (target_branch, _) = persisted_target_state(&fixture).await;
        assert_eq!(target_branch, NEW_TARGET.as_bytes());
    }
}
