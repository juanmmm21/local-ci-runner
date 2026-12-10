//! Pruebas contra un Docker de verdad. Se lanzan a propósito:
//! `cargo test -p lcr-exec -- --ignored` (la primera vez descarga `alpine:3`, unos 4 MB).
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use bollard::Docker;
use bollard::errors::Error as DockerError;
use bollard::models::ContainerCreateBody;
use bollard::query_parameters::{CreateContainerOptionsBuilder, InspectContainerOptions};
use lcr_exec::container::{MANAGED_LABEL, OWNER_PID_LABEL};
use lcr_exec::{ContainerSpec, Engine, ResourceLimits, WORKSPACE_DIR};

const TEST_IMAGE: &str = "alpine:3";

fn workspace(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lcr-test-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create workspace");
    dir
}

async fn exists(docker: &Docker, id: &str) -> bool {
    match docker
        .inspect_container(id, None::<InspectContainerOptions>)
        .await
    {
        Ok(_) => true,
        Err(DockerError::DockerResponseServerError {
            status_code: 404, ..
        }) => false,
        Err(error) => panic!("inspect failed: {error}"),
    }
}

/// Espera a que el borrado lanzado en segundo plano termine.
async fn wait_until_gone(docker: &Docker, id: &str) -> bool {
    for _ in 0..50 {
        if !exists(docker, id).await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn container_runs_with_limits_and_is_removed() {
    let engine = Engine::connect().await.expect("docker");
    engine.ensure_image(TEST_IMAGE).await.expect("image");
    let docker = Docker::connect_with_defaults().expect("docker");
    let host_dir = workspace("lifecycle");
    let mut spec = ContainerSpec::new(TEST_IMAGE, "lifecycle", host_dir.clone());
    spec.limits = ResourceLimits {
        cpu_millis: 500,
        memory_bytes: 256 * 1024 * 1024,
        pids: 128,
    };

    let container = engine.start(&spec).await.expect("start");
    let id = container.id().to_owned();
    let info = docker
        .inspect_container(&id, None::<InspectContainerOptions>)
        .await
        .expect("inspect");
    assert_eq!(info.state.and_then(|state| state.running), Some(true));
    let host = info.host_config.expect("host config");
    assert_eq!(host.privileged, Some(false));
    assert_eq!(host.nano_cpus, Some(500_000_000));
    assert_eq!(host.memory, Some(256 * 1024 * 1024));
    assert_eq!(host.pids_limit, Some(128));
    let mounts = info.mounts.unwrap_or_default();
    assert!(
        mounts
            .iter()
            .any(|mount| mount.destination.as_deref() == Some(WORKSPACE_DIR)),
        "workspace not mounted: {mounts:?}"
    );
    assert!(
        !mounts.iter().any(|mount| mount
            .source
            .as_deref()
            .is_some_and(|source| source.ends_with("docker.sock"))),
        "docker socket must never be mounted"
    );

    container.remove().await.expect("remove");
    assert!(!exists(&docker, &id).await);
    std::fs::remove_dir_all(host_dir).expect("clean workspace");
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn dropped_container_is_removed_in_the_background() {
    let engine = Engine::connect().await.expect("docker");
    engine.ensure_image(TEST_IMAGE).await.expect("image");
    let docker = Docker::connect_with_defaults().expect("docker");
    let host_dir = workspace("drop");
    let container = engine
        .start(&ContainerSpec::new(TEST_IMAGE, "drop", host_dir.clone()))
        .await
        .expect("start");
    let id = container.id().to_owned();
    drop(container);
    assert!(
        wait_until_gone(&docker, &id).await,
        "container {id} survived"
    );
    std::fs::remove_dir_all(host_dir).expect("clean workspace");
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn orphans_of_dead_processes_are_removed_and_live_ones_kept() {
    let engine = Engine::connect().await.expect("docker");
    engine.ensure_image(TEST_IMAGE).await.expect("image");
    let docker = Docker::connect_with_defaults().expect("docker");

    // Un PID que seguro que ya no existe: el de un hijo que ha terminado.
    let mut child = std::process::Command::new("true").spawn().expect("spawn");
    let dead_pid = child.id();
    child.wait().expect("wait");

    let labels = HashMap::from([
        (MANAGED_LABEL.to_owned(), "true".to_owned()),
        (OWNER_PID_LABEL.to_owned(), dead_pid.to_string()),
    ]);
    let name = format!("lcr-test-orphan-{}", std::process::id());
    let orphan = docker
        .create_container(
            Some(CreateContainerOptionsBuilder::default().name(&name).build()),
            ContainerCreateBody {
                image: Some(TEST_IMAGE.to_owned()),
                cmd: Some(vec!["true".to_owned()]),
                labels: Some(labels),
                ..Default::default()
            },
        )
        .await
        .expect("create orphan");

    let host_dir = workspace("alive");
    let alive = engine
        .start(&ContainerSpec::new(TEST_IMAGE, "alive", host_dir.clone()))
        .await
        .expect("start");

    let removed = engine.remove_orphans().await.expect("cleanup");
    assert!(removed >= 1);
    assert!(!exists(&docker, &orphan.id).await, "orphan survived");
    assert!(exists(&docker, alive.id()).await, "live container removed");

    alive.remove().await.expect("remove");
    std::fs::remove_dir_all(host_dir).expect("clean workspace");
}

/// Ejecuta `sh -c script` en el contenedor y devuelve su código de salida y su salida.
async fn sh(container: &lcr_exec::JobContainer, script: &str) -> (i64, String) {
    let argv = ["sh".to_owned(), "-c".to_owned(), script.to_owned()];
    let mut output = String::new();
    let code = container
        .exec(
            &lcr_exec::ExecRequest {
                argv: &argv,
                env: &[],
                working_dir: WORKSPACE_DIR,
            },
            |line| {
                output.push_str(&line.text);
                output.push('\n');
            },
        )
        .await
        .expect("exec");
    (code, output)
}

#[tokio::test]
#[ignore = "needs Docker and network access"]
async fn jobs_run_in_their_own_network_without_seeing_each_other() {
    let engine = Engine::connect().await.expect("docker");
    engine.ensure_image(TEST_IMAGE).await.expect("image");
    let docker = Docker::connect_with_defaults().expect("docker");
    let gateway = engine.job_network().await.expect("job network");
    let first_dir = workspace("net-a");
    let second_dir = workspace("net-b");
    let first = engine
        .start(&ContainerSpec::new(TEST_IMAGE, "net-a", first_dir.clone()))
        .await
        .expect("start a");
    let second = engine
        .start(&ContainerSpec::new(TEST_IMAGE, "net-b", second_dir.clone()))
        .await
        .expect("start b");

    let info = docker
        .inspect_container(second.id(), None::<InspectContainerOptions>)
        .await
        .expect("inspect");
    let host = info.host_config.expect("host config");
    assert_eq!(host.network_mode.as_deref(), Some(lcr_exec::JOB_NETWORK));
    assert_eq!(
        host.cap_drop,
        Some(vec!["NET_RAW".to_owned(), "MKNOD".to_owned()])
    );
    let networks = info
        .network_settings
        .and_then(|settings| settings.networks)
        .expect("networks");
    assert_eq!(networks.len(), 1, "only the job network: {networks:?}");
    let second_ip = networks[lcr_exec::JOB_NETWORK]
        .ip_address
        .clone()
        .expect("ip");

    // El segundo job escucha; el primero no llega a él, pero sí a internet.
    let (code, _) = sh(&second, "nc -lk -p 8080 -e true >/dev/null 2>&1 &").await;
    assert_eq!(code, 0);
    let (code, _) = sh(&second, "nc -z -w2 127.0.0.1 8080").await;
    assert_eq!(code, 0, "the listener is up inside its own job");
    let (code, _) = sh(&first, &format!("nc -z -w2 {second_ip} 8080")).await;
    assert_ne!(code, 0, "a job must not reach another job");
    let (code, output) = sh(
        &first,
        "wget -q -T 10 -O /dev/null https://github.com && echo up",
    )
    .await;
    assert_eq!(code, 0, "jobs need the internet: {output}");

    // Sin `MKNOD`, aunque sea root; `ping` sigue funcionando sin `NET_RAW`.
    let (code, _) = sh(&first, "mknod /tmp/null c 1 3").await;
    assert_ne!(code, 0);
    let (code, output) = sh(&first, &format!("ping -c1 -W2 {gateway}")).await;
    assert_eq!(code, 0, "ping without NET_RAW: {output}");

    first.remove().await.expect("remove a");
    second.remove().await.expect("remove b");
    std::fs::remove_dir_all(first_dir).expect("clean a");
    std::fs::remove_dir_all(second_dir).expect("clean b");
}
