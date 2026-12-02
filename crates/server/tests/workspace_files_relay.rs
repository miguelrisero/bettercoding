use std::{fs, io::Cursor, process::Command};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{Request, StatusCode},
};
use db::models::{
    repo::Repo,
    workspace::{CreateWorkspace, Workspace},
    workspace_repo::{CreateWorkspaceRepo, WorkspaceRepo},
};
use deployment::Deployment;
use local_deployment::LocalDeployment;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

async fn get(app: &Router, uri: &str, relayed: bool) -> (StatusCode, Bytes) {
    let mut request = Request::get(uri);
    if relayed {
        request = request.header(relay_webrtc::WEBRTC_RELAY_HEADER, "1");
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    (
        status,
        to_bytes(response.into_body(), 1 << 20).await.unwrap(),
    )
}

/// Removes the workspace short temporary directory when the test ends, also
/// after a failed assertion. The cleanup helper supports only Linux.
struct ShortTmpCleanup(Uuid);

impl Drop for ShortTmpCleanup {
    fn drop(&mut self) {
        if cfg!(target_os = "linux")
            && let Err(error) = utils::workspace_tmp::remove(self.0)
        {
            if std::thread::panicking() {
                eprintln!("could not remove the short temporary directory: {error}");
            } else {
                panic!("could not remove the short temporary directory: {error}");
            }
        }
    }
}

#[tokio::test]
async fn files_router_keeps_refusals_for_host_relay_requests() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let data = root.join("data");
    let worktrees = root.join("worktrees");
    let home = root.join("home");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&worktrees).unwrap();
    fs::create_dir_all(home.join("config")).unwrap();
    // This integration target owns its environment before deployment caches initialise.
    // A private home keeps the user's global git settings and transcripts out of the fixture.
    unsafe {
        std::env::set_var("BC_DATA_DIR", &data);
        std::env::set_var("BC_WORKTREE_BASE", &worktrees);
        std::env::set_var("HOME", &home);
        std::env::set_var("XDG_CONFIG_HOME", home.join("config"));
        std::env::set_var("DISABLE_WORKTREE_CLEANUP", "1");
        std::env::set_var("DISABLE_CLI_SESSION_REAP", "1");
        std::env::set_var("DISABLE_CLI_TRANSCRIPT_INGEST", "1");
        std::env::remove_var("BC_SHARED_API_BASE");
        std::env::remove_var("BC_SHARED_RELAY_API_BASE");
    }
    let repo_path = root.join("repo");
    fs::create_dir(&repo_path).unwrap();
    for args in [
        vec!["init", "-b", "main"],
        vec![
            "-c",
            "user.name=Relay Test",
            "-c",
            "user.email=relay@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ],
    ] {
        let output = Command::new("git")
            .current_dir(&repo_path)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let shutdown = CancellationToken::new();
    let deployment = LocalDeployment::new(shutdown.child_token()).await.unwrap();
    let workspace_id = Uuid::new_v4();
    let _short_tmp = ShortTmpCleanup(workspace_id);
    let workspace = Workspace::create(
        &deployment.db().pool,
        &CreateWorkspace {
            branch: "relay-test".into(),
            name: Some("relay".into()),
        },
        workspace_id,
    )
    .await
    .unwrap();
    let repo = Repo::find_or_create(&deployment.db().pool, &repo_path, "repo")
        .await
        .unwrap();
    WorkspaceRepo::create_many(
        &deployment.db().pool,
        workspace.id,
        &[CreateWorkspaceRepo {
            repo_id: repo.id,
            target_branch: "main".into(),
        }],
    )
    .await
    .unwrap();
    let base = worktrees.join("relay");
    fs::create_dir(&base).unwrap();
    Workspace::update_container_ref(&deployment.db().pool, workspace.id, base.to_str().unwrap())
        .await
        .unwrap();
    // The fixture sits in its own folder, apart from the workspace config files.
    let docs = base.join("docs");
    fs::create_dir(&docs).unwrap();
    fs::write(docs.join(".env"), "DUMMY=1").unwrap();
    fs::write(docs.join(".gitignore"), "build/\n").unwrap();
    fs::write(docs.join("Server.KEY"), "dummy key").unwrap();
    fs::write(docs.join("README.md"), "readme").unwrap();
    let app = Router::new()
        .nest("/api", server::routes::workspaces::router(&deployment))
        .with_state(deployment.clone());
    let prefix = format!("/api/workspaces/{}/files", workspace.id);
    let every_name = [".env", ".gitignore", "README.md", "Server.KEY"];

    for (relayed, visible, secret_status) in [
        (true, &["README.md"][..], StatusCode::FORBIDDEN),
        (false, &every_name[..], StatusCode::OK),
    ] {
        let (status, body) = get(&app, &format!("{prefix}/list?path=docs"), relayed).await;
        assert_eq!(status, StatusCode::OK, "relayed={relayed}");
        let listing: Value = serde_json::from_slice(&body).unwrap();
        let listed: Vec<_> = listing["data"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["name"].as_str().unwrap())
            .collect();
        assert_eq!(listed, visible, "relayed={relayed}");

        for uri in [
            format!("{prefix}/preview/docs/.env"),
            format!("{prefix}/download?path=docs/.env"),
            format!("{prefix}/download?path=docs/Server.KEY"),
        ] {
            let (status, _) = get(&app, &uri, relayed).await;
            assert_eq!(status, secret_status, "{uri} relayed={relayed}");
        }

        let (status, body) = get(&app, &format!("{prefix}/preview/docs/README.md"), relayed).await;
        assert_eq!(status, StatusCode::OK, "relayed={relayed}");
        assert_eq!(body, "readme");

        let (status, body) = get(&app, &format!("{prefix}/download-zip?path=docs"), relayed).await;
        assert_eq!(status, StatusCode::OK, "relayed={relayed}");
        let archive = zip::ZipArchive::new(Cursor::new(body)).unwrap();
        let mut zipped: Vec<_> = archive.file_names().collect();
        zipped.sort();
        assert_eq!(zipped, visible, "relayed={relayed}");
    }

    shutdown.cancel();
}
