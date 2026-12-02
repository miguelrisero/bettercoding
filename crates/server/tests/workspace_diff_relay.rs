use std::{collections::HashMap, fs, path::Path, process::Command, time::Duration};

use axum::{Router, http::HeaderValue};
use db::models::{
    repo::Repo,
    workspace::{CreateWorkspace, Workspace},
    workspace_repo::{CreateWorkspaceRepo, WorkspaceRepo},
};
use deployment::Deployment;
use futures_util::StreamExt;
use local_deployment::LocalDeployment;
use serde_json::Value;
use services::services::container::ContainerService;
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap()
        .status;
    assert!(status.success(), "git {args:?} failed: {status}");
}

/// Own the exact short temporary directory so a failed assertion still cleans it up.
#[cfg(unix)]
fn short_tmp_fixture(workspace_id: Uuid) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;

    let path = utils::workspace_tmp::path(workspace_id);
    tempfile::Builder::new()
        .prefix(path.file_name().unwrap())
        .rand_bytes(0)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(path.parent().unwrap())
        .unwrap()
}

async fn diff_snapshots(url: &str, marker: Option<&'static str>) -> HashMap<String, Value> {
    let mut request = url.into_client_request().unwrap();
    if let Some(marker) = marker {
        request
            .headers_mut()
            .insert(marker, HeaderValue::from_static("1"));
    }
    timeout(Duration::from_secs(10), async {
        let (mut socket, _) = connect_async(request).await.expect("diff upgrade failed");
        let mut snapshots = HashMap::new();
        while snapshots.len() < 2 {
            let text = socket
                .next()
                .await
                .expect("diff stream closed before both snapshots")
                .expect("diff frame failed")
                .into_text()
                .unwrap_or_else(|_| panic!("expected a text frame"));
            let frame: Value = serde_json::from_str(text.as_str())
                .unwrap_or_else(|_| panic!("expected a JSON frame"));
            let patch = &frame["JsonPatch"][0];
            if patch["op"] == "replace"
                && let Some(repo) = patch["path"]
                    .as_str()
                    .and_then(|path| path.strip_prefix("/entries/"))
            {
                snapshots.insert(repo.to_owned(), patch["value"].clone());
            }
        }
        socket.close(None).await.expect("diff close failed");
        snapshots
    })
    .await
    .expect("diff snapshot timed out")
}

#[tokio::test]
async fn relayed_workspace_diff_omits_remote_only_credential_contents() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let workspace_id = Uuid::new_v4();
    #[cfg(unix)]
    let _short_tmp = short_tmp_fixture(workspace_id);
    for dir in [
        "data",
        "worktrees",
        "home/config",
        "home/data",
        "home/cache",
        ".docker",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let git_config = root.join("gitconfig");
    fs::File::create(&git_config).unwrap();
    // This single-test target owns its environment before deployment starts.
    unsafe {
        std::env::set_var("BC_DATA_DIR", root.join("data"));
        std::env::set_var("BC_WORKTREE_BASE", root.join("worktrees"));
        std::env::set_var("HOME", root.join("home"));
        std::env::set_var("XDG_CONFIG_HOME", root.join("home/config"));
        std::env::set_var("XDG_DATA_HOME", root.join("home/data"));
        std::env::set_var("XDG_CACHE_HOME", root.join("home/cache"));
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("GIT_CONFIG_GLOBAL", git_config);
        std::env::set_var("BC_CLI_TMUX_SOCKET", format!("bc-test-{workspace_id}"));
        std::env::set_var("DISABLE_WORKTREE_CLEANUP", "1");
        std::env::set_var("DISABLE_CLI_SESSION_REAP", "1");
        std::env::set_var("DISABLE_CLI_TRANSCRIPT_INGEST", "1");
        std::env::set_var("DISABLE_LOOP_AUTOMATION", "1");
        std::env::set_var("BC_SHARED_API_BASE", "http://127.0.0.1:1");
        std::env::set_var("BC_SHARED_RELAY_API_BASE", "http://127.0.0.1:1");
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "POSTHOG_API_KEY",
        ] {
            std::env::remove_var(name);
        }
    }

    let repo_path = root.join(".docker");
    let paths = [
        ("config.json", true),
        (".kube/config", true),
        ("infra/admin.kubeconfig.yaml", true),
        ("prod.tfvars", true),
        ("README.md", false),
    ];
    let before = "fixture before\n";
    let after = "fixture after\n";
    git(&repo_path, &["init", "--template=", "-b", "main"]);
    for (path, _) in paths {
        let file = repo_path.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, before).unwrap();
    }
    #[cfg(unix)]
    let quoted = ".kube/quoted\tconfig";
    #[cfg(unix)]
    fs::write(repo_path.join(quoted), before).unwrap();
    let renames = [
        #[cfg(unix)]
        (".kube/renamed\tconfig", "unrestricted-copy.txt"),
        #[cfg(not(unix))]
        (".kube/renamed config", "unrestricted-copy.txt"),
        ("unrestricted-source.txt", "infra/new.kubeconfig.yaml"),
    ];
    for (index, (old, _)) in renames.iter().enumerate() {
        fs::write(repo_path.join(old), format!("rename fixture {index}\n")).unwrap();
    }
    git(&repo_path, &["add", "--", "."]);
    git(
        &repo_path,
        &[
            "-c",
            "user.name=Relay Test",
            "-c",
            "user.email=relay@example.com",
            "commit",
            "-m",
            "fixture",
        ],
    );

    git(&root, &["clone", "--local", "--", ".docker", ".kube"]);

    let shutdown = CancellationToken::new();
    let _shutdown_guard = shutdown.clone().drop_guard();
    let deployment = LocalDeployment::new(shutdown.child_token()).await.unwrap();
    let pool = &deployment.db().pool;
    let workspace = Workspace::create(
        pool,
        &CreateWorkspace {
            branch: "relay-diff-test".into(),
            name: Some("relay diff".into()),
        },
        workspace_id,
    )
    .await
    .unwrap();
    let repo = Repo::find_or_create(pool, &repo_path, ".docker")
        .await
        .unwrap();
    assert_eq!(repo.name, ".docker");
    let refused_repo = Repo::find_or_create(pool, &root.join(".kube"), ".kube")
        .await
        .unwrap();
    assert_eq!(refused_repo.name, ".kube");
    WorkspaceRepo::create_many(
        pool,
        workspace.id,
        &[repo.id, refused_repo.id].map(|repo_id| CreateWorkspaceRepo {
            repo_id,
            target_branch: "main".into(),
        }),
    )
    .await
    .unwrap();
    let workspace_root = deployment
        .container()
        .ensure_container_exists(&workspace)
        .await
        .unwrap();
    let worktree = Path::new(&workspace_root).join(&repo.name);
    fs::write(Path::new(&workspace_root).join(".kube/README.md"), after).unwrap();
    for (path, _) in paths {
        fs::write(worktree.join(path), after).unwrap();
    }
    #[cfg(unix)]
    fs::write(worktree.join(quoted), after).unwrap();
    for (old, new) in renames {
        fs::rename(worktree.join(old), worktree.join(new)).unwrap();
    }

    let app = Router::new()
        .nest("/api", server::routes::workspaces::router(&deployment))
        .with_state(deployment.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "ws://{}/api/workspaces/{workspace_id}/git/diff/ws",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
            .unwrap();
    });

    for marker in [
        None,
        Some(relay_webrtc::WEBRTC_RELAY_HEADER),
        Some(relay_client::RELAY_HEADER),
    ] {
        let snapshots = diff_snapshots(&url, marker).await;
        let refused_snapshot = &snapshots[".kube"]["README.md"]["content"];
        assert_eq!(refused_snapshot["change"].as_str(), Some("modified"));
        assert_eq!(
            refused_snapshot["oldPath"].as_str(),
            Some(".kube/README.md")
        );
        assert_eq!(
            refused_snapshot["newPath"].as_str(),
            Some(".kube/README.md")
        );
        assert_eq!(
            refused_snapshot["contentOmitted"].as_bool(),
            Some(marker.is_some()),
            ".kube/README.md, marker={marker:?}"
        );
        assert_eq!(refused_snapshot["hidden"].as_bool(), Some(marker.is_some()));
        if marker.is_some() {
            assert!(
                refused_snapshot["oldContent"].is_null(),
                "old contents sent"
            );
            assert!(
                refused_snapshot["newContent"].is_null(),
                "new contents sent"
            );
        } else {
            assert!(refused_snapshot["oldContent"].as_str() == Some(before));
            assert!(refused_snapshot["newContent"].as_str() == Some(after));
        }

        let snapshot = snapshots[&repo.name]
            .as_object()
            .expect("expected a repo snapshot");
        for (path, remote_only) in paths {
            let diff = &snapshot
                .get(path)
                .unwrap_or_else(|| panic!("missing {path}"))["content"];
            let full_path = format!("{}/{path}", repo.name);
            let omitted = marker.is_some() && remote_only;
            assert_eq!(diff["change"].as_str(), Some("modified"), "{path}");
            assert_eq!(diff["oldPath"].as_str(), Some(full_path.as_str()), "{path}");
            assert_eq!(diff["newPath"].as_str(), Some(full_path.as_str()), "{path}");
            assert_eq!(
                diff["contentOmitted"].as_bool(),
                Some(omitted),
                "{path}, marker={marker:?}"
            );
            assert_eq!(diff["hidden"].as_bool(), Some(omitted), "{path}");
            if omitted {
                assert!(diff["oldContent"].is_null(), "{path}: old contents sent");
                assert!(diff["newContent"].is_null(), "{path}: new contents sent");
            } else {
                assert!(
                    diff["oldContent"].as_str() == Some(before),
                    "{path}: old contents differ"
                );
                assert!(
                    diff["newContent"].as_str() == Some(after),
                    "{path}: new contents differ"
                );
            }
        }
        if marker.is_some() {
            for (old, new, change) in renames
                .map(|(old, new)| (old, new, "renamed"))
                .into_iter()
                .chain([
                    #[cfg(unix)]
                    (quoted, quoted, "modified"),
                ])
            {
                let diff = &snapshot.get(new).unwrap_or_else(|| panic!("missing {new}"))["content"];
                let old_path = format!("{}/{old}", repo.name);
                let new_path = format!("{}/{new}", repo.name);
                assert_eq!(diff["change"].as_str(), Some(change), "{new}");
                assert_eq!(diff["oldPath"].as_str(), Some(old_path.as_str()), "{new}");
                assert_eq!(diff["newPath"].as_str(), Some(new_path.as_str()), "{new}");
                assert_eq!(diff["contentOmitted"].as_bool(), Some(true), "{new}");
                assert_eq!(diff["hidden"].as_bool(), Some(true), "{new}");
                assert!(diff["oldContent"].is_null(), "{new}: old contents sent");
                assert!(diff["newContent"].is_null(), "{new}: new contents sent");
            }
        }
    }

    drop(_shutdown_guard);
    timeout(Duration::from_secs(10), server)
        .await
        .expect("diff server shutdown timed out")
        .unwrap();
}
