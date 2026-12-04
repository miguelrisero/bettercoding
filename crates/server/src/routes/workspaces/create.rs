use std::collections::HashMap;

use axum::{Json, extract::State, response::Json as ResponseJson};
use db::models::{
    requests::{
        CreateAndStartWorkspaceRequest, CreateAndStartWorkspaceResponse, CreateWorkspaceApiRequest,
    },
    workspace::{CreateWorkspace, Workspace},
};
use deployment::Deployment;
use services::services::container::ContainerService;
use utils::response::ApiResponse;
use uuid::Uuid;

use crate::{
    DeploymentImpl,
    error::ApiError,
    routes::workspaces::attachments::{
        ImportedIssueAttachment, import_issue_attachments_from_remote,
    },
};

static TITLE_GENERATION_SEMAPHORE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

pub(crate) async fn create_workspace_record(
    deployment: &DeploymentImpl,
    name: Option<String>,
) -> Result<Workspace, ApiError> {
    let workspace_id = Uuid::new_v4();
    let branch_label = name
        .as_deref()
        .filter(|branch_label| !branch_label.is_empty())
        .unwrap_or("workspace");
    let git_branch_name = deployment
        .container()
        .git_branch_from_workspace(&workspace_id, branch_label)
        .await;

    let workspace = Workspace::create(
        &deployment.db().pool,
        &CreateWorkspace {
            branch: git_branch_name,
            name: name.filter(|workspace_name| !workspace_name.is_empty()),
        },
        workspace_id,
    )
    .await?;

    #[cfg(unix)]
    if let Err(error) =
        workspace_manager::WorkspaceManager::ensure_short_tmp(&deployment.db().pool, workspace.id)
            .await
    {
        match workspace_manager::WorkspaceManager::delete_record_with_short_tmp(
            &deployment.db().pool,
            workspace.id,
        )
        .await
        {
            Ok(rows) if rows > 0 => {}
            result => {
                tracing::warn!(workspace_id = %workspace.id, ?result, "Failed creation retains the workspace record and short temporary resource")
            }
        }
        return Err(error.into());
    }
    Ok(workspace)
}

pub async fn create_workspace(
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<CreateWorkspaceApiRequest>,
) -> Result<ResponseJson<ApiResponse<Workspace>>, ApiError> {
    let workspace = create_workspace_record(&deployment, payload.name).await?;

    deployment
        .track_if_analytics_allowed(
            "workspace_created",
            serde_json::json!({
                "workspace_id": workspace.id.to_string(),
            }),
        )
        .await;

    Ok(ResponseJson(ApiResponse::success(workspace)))
}

fn normalize_prompt(prompt: &str) -> Option<String> {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn escape_markdown_label(label: &str) -> String {
    let mut escaped = String::with_capacity(label.len());
    for ch in label.chars() {
        if matches!(ch, '[' | ']' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn build_workspace_attachment_markdown(
    file: &ImportedIssueAttachment,
    label: &str,
    uses_image_markdown: bool,
) -> String {
    let path = format!(".vibe-attachments/{}", file.file.file_path);
    let normalized_label = if label.trim().is_empty() {
        file.file.original_name.as_str()
    } else {
        label
    };
    let escaped_label = escape_markdown_label(normalized_label);

    if uses_image_markdown {
        format!("![{}]({})", escaped_label, path)
    } else {
        format!("[{}]({})", escaped_label, path)
    }
}

struct ParsedAttachmentMarkdown<'a> {
    attachment_id: Uuid,
    label: &'a str,
    uses_image_markdown: bool,
    end: usize,
}

fn find_unescaped_char(haystack: &str, target: char) -> Option<usize> {
    let mut escaped = false;

    for (index, ch) in haystack.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }

        if ch == '\\' {
            escaped = true;
            continue;
        }

        if ch == target {
            return Some(index);
        }
    }

    None
}

fn parse_attachment_markdown_at(
    prompt: &str,
    start: usize,
) -> Option<ParsedAttachmentMarkdown<'_>> {
    let rest = prompt.get(start..)?;
    let (uses_image_markdown, label_start_offset) = if rest.starts_with("![") {
        (true, 2)
    } else if rest.starts_with('[') {
        (false, 1)
    } else {
        return None;
    };

    let label_rest = rest.get(label_start_offset..)?;
    let label_end_offset = find_unescaped_char(label_rest, ']')?;
    let label = &label_rest[..label_end_offset];

    let after_label = label_rest.get(label_end_offset + 1..)?;
    let attachment_prefix = "(attachment://";
    if !after_label.starts_with(attachment_prefix) {
        return None;
    }

    let attachment_id_start =
        start + label_start_offset + label_end_offset + 1 + attachment_prefix.len();
    let attachment_id_rest = prompt.get(attachment_id_start..)?;
    let attachment_id_end_offset = attachment_id_rest.find(')')?;
    let attachment_id = Uuid::parse_str(&attachment_id_rest[..attachment_id_end_offset]).ok()?;

    Some(ParsedAttachmentMarkdown {
        attachment_id,
        label,
        uses_image_markdown,
        end: attachment_id_start + attachment_id_end_offset + 1,
    })
}

fn rewrite_imported_issue_attachments_markdown(
    prompt: &str,
    imported_attachments: &[ImportedIssueAttachment],
) -> String {
    if imported_attachments.is_empty() {
        return prompt.to_string();
    }

    let imported_by_attachment_id = imported_attachments
        .iter()
        .map(|attachment| (attachment.attachment_id, attachment))
        .collect::<HashMap<_, _>>();
    let mut rewritten = String::with_capacity(prompt.len());
    let mut index = 0;

    while index < prompt.len() {
        if let Some(parsed) = parse_attachment_markdown_at(prompt, index)
            && let Some(attachment) = imported_by_attachment_id.get(&parsed.attachment_id)
        {
            rewritten.push_str(&build_workspace_attachment_markdown(
                attachment,
                parsed.label,
                parsed.uses_image_markdown,
            ));
            index = parsed.end;
            continue;
        }

        let Some(ch) = prompt[index..].chars().next() else {
            break;
        };
        rewritten.push(ch);
        index += ch.len_utf8();
    }

    rewritten
}

pub async fn create_and_start_workspace(
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<CreateAndStartWorkspaceRequest>,
) -> Result<ResponseJson<ApiResponse<CreateAndStartWorkspaceResponse>>, ApiError> {
    let CreateAndStartWorkspaceRequest {
        name,
        repos,
        linked_issue,
        executor_config,
        prompt,
        attachment_ids,
    } = payload;

    let mut workspace_prompt = normalize_prompt(&prompt).ok_or_else(|| {
        ApiError::BadRequest(
            "A workspace prompt is required. Provide a non-empty `prompt`.".to_string(),
        )
    })?;

    if repos.is_empty() {
        return Err(ApiError::BadRequest(
            "At least one repository is required".to_string(),
        ));
    }

    executor_config
        .executor
        .validate_cli_prompt(&workspace_prompt)
        .map_err(ApiError::Executor)?;
    let mut managed_workspace = deployment
        .workspace_manager()
        .load_managed_workspace(create_workspace_record(&deployment, name).await?)
        .await?;

    for repo in &repos {
        managed_workspace
            .add_repository(repo, deployment.git())
            .await
            .map_err(ApiError::from)?;
    }

    if let Some(ids) = &attachment_ids {
        managed_workspace.associate_attachments(ids).await?;
    }

    if let Some(linked_issue) = &linked_issue
        && let Ok(client) = deployment.remote_client()
    {
        match import_issue_attachments_from_remote(
            &client,
            deployment.file(),
            linked_issue.issue_id,
        )
        .await
        {
            Ok(imported_attachments) if !imported_attachments.is_empty() => {
                let imported_ids = imported_attachments
                    .iter()
                    .map(|imported| imported.file.id)
                    .collect::<Vec<_>>();

                if let Err(e) = managed_workspace.associate_attachments(&imported_ids).await {
                    tracing::warn!("Failed to associate imported files with workspace: {}", e);
                }

                workspace_prompt = rewrite_imported_issue_attachments_markdown(
                    &workspace_prompt,
                    &imported_attachments,
                );

                tracing::info!(
                    "Imported {} files from issue {}",
                    imported_ids.len(),
                    linked_issue.issue_id
                );
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(
                    "Failed to import issue attachments for issue {}: {}",
                    linked_issue.issue_id,
                    e
                );
            }
        }
    }

    let workspace = managed_workspace.workspace.clone();
    tracing::info!("Created workspace {}", workspace.id);

    // CLI-first: the prompt is parked for the workspace's CLI terminal and
    // runs in interactive claude there; only setup scripts (if any) spawn a
    // headless process. The chat-driven path (`start_workspace`) remains for
    // MCP/automation callers.
    let execution_process = deployment
        .container()
        .start_workspace_cli(&workspace, executor_config.clone(), workspace_prompt)
        .await?;

    // Generate a concise title AND a descriptive branch from the first message
    // in the BACKGROUND — creation is never blocked. Spawned AFTER
    // start_workspace_cli so the worktree exists before we rename its branch
    // (the rename can't then race worktree creation). The rename is
    // compare-and-set on the original heuristic branch, so a manual rename in
    // the window wins. Both updates reach the UI via the workspaces change-hook.
    {
        let deployment = deployment.clone();
        let first_message = prompt.clone();
        let workspace = workspace.clone();
        tokio::spawn(async move {
            apply_generated_workspace_names(&deployment, &workspace, &first_message).await;
        });
    }

    deployment
        .track_if_analytics_allowed(
            "workspace_created_and_started",
            serde_json::json!({
                "executor": &executor_config.executor,
                "variant": &executor_config.variant,
                "workspace_id": workspace.id.to_string(),
            }),
        )
        .await;

    Ok(ResponseJson(ApiResponse::success(
        CreateAndStartWorkspaceResponse {
            workspace,
            execution_process,
        },
    )))
}

/// Background best-effort naming. Three paths:
///
/// 0. A name the caller chose (MCP, API) is kept, and only seeds the branch. The
///    web app sends the prompt's first line (maybe truncated) as the name, so
///    any name that is not a prefix of that line was chosen on purpose.
/// 1. If the first line already reads like a deliberate title (Miguel's
///    `keyword -> gist` format, or a short first line with a body), we KEEP it
///    verbatim and derive the branch deterministically from it — no model call,
///    so hinted creations are instant.
/// 2. Otherwise we ask Haiku for a concise `keyword -> gist` title + branch slug.
///
/// Either way the name write is compare-and-set on the pre-spawn snapshot name
/// and the branch rename is compare-and-set on the heuristic branch, so a manual
/// rename (or an MCP-provided name) that landed in the window always wins. Any
/// failure leaves the heuristic name/branch and is logged. Spawned only after
/// the worktree exists, so the git rename can't race worktree creation.
async fn apply_generated_workspace_names(
    deployment: &DeploymentImpl,
    workspace: &Workspace,
    first_message: &str,
) {
    if let Some(name) = workspace
        .name
        .as_deref()
        .filter(|name| is_explicit_name(name, first_message))
    {
        apply_name_and_branch(deployment, workspace, name, name).await;
        return;
    }

    // Path 1: a deliberate first-line title hint wins — keep it verbatim, no
    // model call, branch derived deterministically from the hint.
    if let Some(hint) = executors::title_gen::first_line_title_hint(first_message) {
        apply_name_and_branch(deployment, workspace, &hint, &hint).await;
        return;
    }

    // Path 2: ask Haiku for a `keyword -> gist` title + branch slug, but never
    // queue an unbounded number of npx/model processes during creation bursts.
    let names = {
        let Ok(_permit) = TITLE_GENERATION_SEMAPHORE.try_acquire() else {
            tracing::debug!(
                workspace_id = %workspace.id,
                "Skipping model-generated workspace title: concurrency limit reached"
            );
            return;
        };
        executors::title_gen::generate_workspace_names(first_message).await
    };
    let Some(names) = names else {
        return;
    };
    apply_name_and_branch(deployment, workspace, &names.title, &names.branch_slug).await;
}

/// Whether `name` was chosen by the caller rather than cut from the prompt.
fn is_explicit_name(name: &str, prompt: &str) -> bool {
    let first_line = prompt.trim().lines().next().unwrap_or_default();
    let name = name.trim();
    !name.is_empty() && !first_line.starts_with(name)
}

/// Compare-and-set the workspace `name` to `title` (only if it still equals the
/// pre-spawn snapshot) and rename the branch from `branch_seed` (only if the
/// branch is still the heuristic one). Shared by the hint and Haiku paths.
async fn apply_name_and_branch(
    deployment: &DeploymentImpl,
    workspace: &Workspace,
    title: &str,
    branch_seed: &str,
) {
    let pool = &deployment.db().pool;

    // Compare-and-set on the name: only overwrite if it is still the value the
    // workspace was created with (the snapshot). A manual rename or an
    // MCP-provided name that landed in the window is NULL-safe-preserved.
    match Workspace::update_name_if_unchanged(pool, workspace.id, title, workspace.name.as_deref())
        .await
    {
        Ok(false) => tracing::debug!(
            "Skipping generated title for {}: name already changed",
            workspace.id
        ),
        Ok(true) => {}
        Err(e) => tracing::warn!(
            "Failed to apply generated title to workspace {}: {e}",
            workspace.id
        ),
    }

    // Compare-and-set: only rename if the branch is still the heuristic one the
    // workspace was created with. The user may have manually renamed it in the
    // naming window, and we must not clobber that.
    let current = match Workspace::find_by_id(pool, workspace.id).await {
        Ok(Some(ws)) => ws,
        Ok(None) => return, // workspace deleted meanwhile
        Err(e) => {
            tracing::warn!(
                "Failed to reload workspace {} before branch rename: {e}",
                workspace.id
            );
            return;
        }
    };
    if current.branch != workspace.branch {
        tracing::debug!(
            "Skipping generated branch rename for {}: branch already changed",
            workspace.id
        );
        return;
    }

    // `git_branch_from_workspace_with_len` re-slugifies the seed, so passing a
    // raw title containing " -> " is safe (it degrades to a hyphenated slug).
    let new_branch = deployment
        .container()
        .git_branch_from_workspace_with_len(&workspace.id, branch_seed, 40)
        .await;
    // An un-sluggable seed (all-CJK/emoji/punctuation hint) yields an empty
    // slug and a degenerate "<prefix>/<uuid>-" branch — keep the heuristic
    // branch instead, mirroring the model path's empty-branch_slug bail-out.
    // (A non-empty slug never ends in '-': git_branch_id_with_len trims it.)
    if new_branch.ends_with('-') {
        tracing::debug!(
            "Skipping generated branch rename for {}: seed yields empty slug",
            workspace.id
        );
        return;
    }
    if new_branch == current.branch {
        return;
    }

    if let Err(e) =
        super::git::rename_workspace_branch(deployment, &current, &new_branch, true).await
    {
        tracing::info!(
            "Kept heuristic branch for workspace {} (generated rename to '{}' failed: {e:?})",
            workspace.id,
            new_branch
        );
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use db::models::file::File;
    use uuid::Uuid;

    use super::{
        ImportedIssueAttachment, is_explicit_name, rewrite_imported_issue_attachments_markdown,
    };

    #[test]
    fn only_a_name_cut_from_the_prompt_is_replaced_by_a_generated_one() {
        let prompt = "  fix the flaky login test because it keeps failing\nmore detail";
        // The web app sends the first line, sometimes cut at a word boundary.
        assert!(!is_explicit_name(
            "fix the flaky login test because it keeps failing",
            prompt
        ));
        assert!(!is_explicit_name("fix the flaky login test", prompt));
        assert!(!is_explicit_name("  ", prompt));
        // MCP and API callers name the workspace themselves.
        assert!(is_explicit_name("auth -> flaky login test", prompt));
    }

    fn imported_file(
        attachment_id: Uuid,
        original_name: &str,
        file_path: &str,
        mime_type: Option<&str>,
    ) -> ImportedIssueAttachment {
        ImportedIssueAttachment {
            attachment_id,
            file: File {
                id: Uuid::new_v4(),
                file_path: file_path.to_string(),
                original_name: original_name.to_string(),
                mime_type: mime_type.map(str::to_string),
                size_bytes: 123,
                hash: "hash".to_string(),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
        }
    }

    #[test]
    fn rewrites_imported_non_image_attachment_links() {
        let attachment_id = Uuid::new_v4();
        let prompt = format!("[proposal.pdf](attachment://{})", attachment_id);
        let imported = vec![imported_file(
            attachment_id,
            "proposal.pdf",
            "abc_proposal.pdf",
            Some("application/pdf"),
        )];

        let rewritten = rewrite_imported_issue_attachments_markdown(&prompt, &imported);

        assert_eq!(
            rewritten,
            "[proposal.pdf](.vibe-attachments/abc_proposal.pdf)"
        );
    }

    #[test]
    fn preserves_authored_image_markdown_for_imported_images() {
        let attachment_id = Uuid::new_v4();
        let prompt = format!("![diagram.png](attachment://{})", attachment_id);
        let imported = vec![imported_file(
            attachment_id,
            "diagram.png",
            "xyz_diagram.png",
            Some("image/png"),
        )];

        let rewritten = rewrite_imported_issue_attachments_markdown(&prompt, &imported);

        assert_eq!(
            rewritten,
            "![diagram.png](.vibe-attachments/xyz_diagram.png)"
        );
    }

    #[test]
    fn preserves_authored_link_markdown_for_imported_images() {
        let attachment_id = Uuid::new_v4();
        let prompt = format!("[diagram.png](attachment://{})", attachment_id);
        let imported = vec![imported_file(
            attachment_id,
            "diagram.png",
            "xyz_diagram.png",
            Some("image/png"),
        )];

        let rewritten = rewrite_imported_issue_attachments_markdown(&prompt, &imported);

        assert_eq!(
            rewritten,
            "[diagram.png](.vibe-attachments/xyz_diagram.png)"
        );
    }

    #[test]
    fn preserves_authored_image_markdown_for_imported_non_images() {
        let attachment_id = Uuid::new_v4();
        let prompt = format!("![proposal.pdf](attachment://{})", attachment_id);
        let imported = vec![imported_file(
            attachment_id,
            "proposal.pdf",
            "abc_proposal.pdf",
            Some("application/pdf"),
        )];

        let rewritten = rewrite_imported_issue_attachments_markdown(&prompt, &imported);

        assert_eq!(
            rewritten,
            "![proposal.pdf](.vibe-attachments/abc_proposal.pdf)"
        );
    }

    #[test]
    fn leaves_unknown_attachment_references_unchanged() {
        let prompt = format!("[proposal.pdf](attachment://{})", Uuid::new_v4());
        let imported = vec![imported_file(
            Uuid::new_v4(),
            "proposal.pdf",
            "abc_proposal.pdf",
            Some("application/pdf"),
        )];

        let rewritten = rewrite_imported_issue_attachments_markdown(&prompt, &imported);

        assert_eq!(rewritten, prompt);
    }

    #[test]
    fn rewrites_multiple_attachments_and_leaves_other_links_alone() {
        let image_attachment_id = Uuid::new_v4();
        let file_attachment_id = Uuid::new_v4();
        let prompt = format!(
            "See [doc.pdf](attachment://{}) and ![shot.png](attachment://{}). https://example.com",
            file_attachment_id, image_attachment_id
        );
        let imported = vec![
            imported_file(
                file_attachment_id,
                "doc.pdf",
                "doc_file.pdf",
                Some("application/pdf"),
            ),
            imported_file(
                image_attachment_id,
                "shot.png",
                "shot_file.png",
                Some("image/png"),
            ),
        ];

        let rewritten = rewrite_imported_issue_attachments_markdown(&prompt, &imported);

        assert_eq!(
            rewritten,
            "See [doc.pdf](.vibe-attachments/doc_file.pdf) and ![shot.png](.vibe-attachments/shot_file.png). https://example.com"
        );
    }
}
