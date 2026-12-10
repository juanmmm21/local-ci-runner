//! El cortafuegos de la red de los jobs (ADR 0025), probado de verdad sin tocar la red del PC: las
//! reglas que imprime `lcr daemon firewall` se cargan en un contenedor desechable con su propia
//! red, donde `tests/firewall/probe.sh` monta una maqueta del PC (la red de los jobs en `lcr0`, la
//! red de casa, internet y las IP del PC en casa y en Tailscale) y mide qué alcanza un job antes y
//! después.
//!
//! Necesita Docker y red (baja `alpine:3` y sus paquetes):
//! `cargo test -p lcr-cli --test firewall -- --ignored`.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::path::Path;
use std::process::Command;

use bollard::Docker;
use bollard::container::LogOutput;
use bollard::errors::Error as DockerError;
use bollard::models::{ContainerCreateBody, HostConfig};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, LogsOptionsBuilder,
    RemoveContainerOptionsBuilder,
};
use futures_util::StreamExt;

const IMAGE: &str = "alpine:3";

#[tokio::test]
#[ignore = "needs Docker and the network"]
async fn the_firewall_keeps_jobs_off_the_home_network_and_the_pc() {
    let output = Command::new(env!("CARGO_BIN_EXE_lcr"))
        .args(["daemon", "firewall"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let dir = std::env::temp_dir().join(format!("lcr-firewall-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let rules = dir.join("rules.nft");
    std::fs::write(&rules, &output.stdout).unwrap();
    let probe = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/firewall/probe.sh");
    let probe = probe.canonicalize().unwrap();

    let docker = Docker::connect_with_local_defaults().unwrap();
    let mut pull = docker.create_image(
        Some(
            CreateImageOptionsBuilder::default()
                .from_image(IMAGE)
                .build(),
        ),
        None,
        None,
    );
    while let Some(progress) = pull.next().await {
        progress.unwrap();
    }
    let name = format!("lcr-firewall-test-{}", std::process::id());
    // Solo este contenedor de prueba lleva NET_ADMIN y SYS_ADMIN: los necesita para crear sus
    // espacios de red y cargar las reglas, que se quedan dentro de su propia red.
    let body = ContainerCreateBody {
        image: Some(IMAGE.to_owned()),
        cmd: Some(vec!["sh".to_owned(), "/probe.sh".to_owned()]),
        host_config: Some(HostConfig {
            binds: Some(vec![
                format!("{}:/rules.nft:ro", rules.display()),
                format!("{}:/probe.sh:ro", probe.display()),
            ]),
            cap_add: Some(vec!["NET_ADMIN".to_owned(), "SYS_ADMIN".to_owned()]),
            security_opt: Some(vec!["apparmor=unconfined".to_owned()]),
            sysctls: Some([("net.ipv4.ip_forward".to_owned(), "1".to_owned())].into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let created = docker
        .create_container(
            Some(CreateContainerOptionsBuilder::default().name(&name).build()),
            body,
        )
        .await
        .unwrap();
    let outcome = run(&docker, &created.id).await;
    let removed = docker
        .remove_container(
            &created.id,
            Some(RemoveContainerOptionsBuilder::default().force(true).build()),
        )
        .await;
    let _ = std::fs::remove_dir_all(&dir);
    let (code, log) = outcome.unwrap();
    removed.unwrap();
    println!("{log}");
    assert_eq!(code, 0, "the probe found something wrong:\n{log}");
    assert!(log.contains("== 0 wrong"));
}

async fn run(docker: &Docker, id: &str) -> Result<(i64, String), DockerError> {
    docker
        .start_container(id, None::<bollard::query_parameters::StartContainerOptions>)
        .await?;
    let mut log = String::new();
    let mut output = docker.logs(
        id,
        Some(
            LogsOptionsBuilder::default()
                .follow(true)
                .stdout(true)
                .stderr(true)
                .build(),
        ),
    );
    while let Some(chunk) = output.next().await {
        match chunk? {
            LogOutput::StdOut { message }
            | LogOutput::StdErr { message }
            | LogOutput::Console { message } => log.push_str(&String::from_utf8_lossy(&message)),
            LogOutput::StdIn { .. } => {}
        }
    }
    let mut waited =
        docker.wait_container(id, None::<bollard::query_parameters::WaitContainerOptions>);
    let code = match waited.next().await {
        Some(Ok(response)) => response.status_code,
        Some(Err(DockerError::DockerContainerWaitError { code, .. })) => code,
        Some(Err(error)) => return Err(error),
        None => -1,
    };
    Ok((code, log))
}
