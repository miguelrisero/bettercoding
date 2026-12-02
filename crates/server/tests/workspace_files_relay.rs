use std::{collections::BTreeMap, fs, io::Cursor, process::Command};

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

/// The names a `list` of `dir` returns, or `None` for a 403.
async fn listed(app: &Router, prefix: &str, dir: &str, relayed: bool) -> Option<Vec<String>> {
    let (status, body) = get(app, &format!("{prefix}/list?path={dir}"), relayed).await;
    if status == StatusCode::FORBIDDEN {
        return None;
    }
    assert_eq!(status, StatusCode::OK, "{dir} relayed={relayed}");
    let listing: Value = serde_json::from_slice(&body).unwrap();
    Some(
        listing["data"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["name"].as_str().unwrap().to_owned())
            .collect(),
    )
}

/// The sorted entry names of a `download-zip` of `dir`, or `None` for a 403.
async fn zipped(app: &Router, prefix: &str, dir: &str, relayed: bool) -> Option<Vec<String>> {
    let (status, body) = get(app, &format!("{prefix}/download-zip?path={dir}"), relayed).await;
    if status == StatusCode::FORBIDDEN {
        return None;
    }
    assert_eq!(status, StatusCode::OK, "{dir} relayed={relayed}");
    let archive = zip::ZipArchive::new(Cursor::new(body)).unwrap();
    let mut names: Vec<_> = archive.file_names().map(str::to_owned).collect();
    names.sort();
    Some(names)
}

/// Own the exact directory the container uses so teardown covers every Unix target.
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
    let global_git_config = root.join("gitconfig");
    fs::File::create(&global_git_config).unwrap();
    // This integration target owns its environment before deployment caches initialise.
    unsafe {
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("GIT_CONFIG_GLOBAL", &global_git_config);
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
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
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
    #[cfg(unix)]
    let short_tmp = short_tmp_fixture(workspace_id);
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
        assert_eq!(
            listed(&app, &prefix, "docs", relayed).await.unwrap(),
            visible,
            "relayed={relayed}"
        );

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

        assert_eq!(
            zipped(&app, &prefix, "docs", relayed).await.unwrap(),
            visible,
            "relayed={relayed}"
        );
    }

    // Credential files that only relayed requests refuse; local reads open them.
    let credential_files = [
        ".kube/config",
        ".docker/config.json",
        ".config/gh/hosts.yml",
        ".ssh/config",
        ".dev.vars",
        "prod.tfvars",
        "prod.tfvars.json",
        "terraform.tfvars.bak",
        "prod.tfvars.json.bak",
        "prod.tfvars~",
        ".prod.tfvars.swp",
        "tfplan",
        "prod.tfplan",
        ".aws/sso/cache/token.json",
        ".config/gcloud/configurations/config_default",
        ".terraformrc",
        "vault.kdbx",
        "vault.kdbx.bak",
        "vault.kdb",
        ".gnupg/pubring.kbx",
        ".azure/msal_token_cache.json",
        "terraform.rc",
        ".vault-token",
        ".my.cnf",
        ".s3cfg",
        ".boto",
        ".dockercfg",
        "rclone.conf",
        "kubeconfig.yaml",
        "infra/admin.kubeconfig",
        "admin.kubeconfig.yaml",
        "admin.kubeconfig.bak",
        "admin.kubeconfig~",
        "kind-kubeconfig",
        "prod-kubeconfig.yaml",
        "kube_config_cluster.yml",
        "terraform.tfstate",
        "terraform.tfstate.backup",
        "terraform.tfstate.backup.20261202",
        "terraform.tfstate.1700000000.backup",
        ".config/hub",
    ];
    let remote = base.join("remote");
    for path in credential_files
        .iter()
        .chain(&["notes.md", ".config/gh/config.yml"])
    {
        let file = remote.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "dummy").unwrap();
    }
    let mut credentials_by_dir = BTreeMap::<String, Vec<&str>>::new();
    for path in credential_files {
        let (dir, name) = path
            .rsplit_once('/')
            .map_or(("remote".to_owned(), path), |(dir, name)| {
                (format!("remote/{dir}"), name)
            });
        credentials_by_dir.entry(dir).or_default().push(name);
        for uri in [
            format!("{prefix}/preview/remote/{path}"),
            format!("{prefix}/download?path=remote/{path}"),
        ] {
            assert_eq!(
                get(&app, &uri, true).await.0,
                StatusCode::FORBIDDEN,
                "{uri}"
            );
            let (status, body) = get(&app, &uri, false).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert!(body == "dummy", "{uri}: contents differ");
        }
    }
    for (dir, credentials) in credentials_by_dir {
        for relayed in [true, false] {
            let listing = listed(&app, &prefix, &dir, relayed).await;
            let archive = zipped(&app, &prefix, &dir, relayed).await;
            for names in [&listing, &archive] {
                assert!(relayed || names.is_some(), "local {dir}");
                for name in &credentials {
                    let visible = names
                        .as_ref()
                        .is_some_and(|names| names.iter().any(|entry| entry.as_str() == *name));
                    assert_eq!(visible, !relayed, "{dir}/{name} relayed={relayed}");
                }
            }
            match (dir.as_str(), relayed) {
                ("remote", true) => assert_eq!(archive.unwrap(), ["notes.md"]),
                ("remote/.config/gh", true) => assert_eq!(listing.unwrap(), ["config.yml"]),
                ("remote", false) => assert_eq!(archive.unwrap().len(), credential_files.len() + 2),
                _ => {}
            }
        }
    }

    shutdown.cancel();
    #[cfg(unix)]
    short_tmp.close().unwrap();
}
