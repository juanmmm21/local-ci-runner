//! Red propia de los jobs (ADR 0024): una red `bridge` de Docker solo para `lcr`, con su
//! interfaz de nombre fijo y sin tráfico entre contenedores.
//!
//! En la red `bridge` por defecto un job ve cualquier otro contenedor del PC y comparte interfaz
//! con ellos. En la suya, cada job solo habla con internet y con el PC (el servicio de
//! resultados escucha en su pasarela), y el nombre fijo de la interfaz ([`JOB_BRIDGE`]) es el
//! asidero para que un cortafuegos del sistema le cierre la red de casa sin tocar lo demás.

use std::collections::HashMap;
use std::net::Ipv4Addr;

use bollard::models::{Ipam, NetworkCreateRequest, NetworkInspect};

/// Nombre de la red de Docker donde corren los jobs.
pub const JOB_NETWORK: &str = "lcr-jobs";
/// Interfaz del PC para esa red; Linux deja como mucho 15 caracteres.
pub const JOB_BRIDGE: &str = "lcr0";

const BRIDGE_NAME_OPTION: &str = "com.docker.network.bridge.name";
const ICC_OPTION: &str = "com.docker.network.bridge.enable_icc";

/// Petición con la que se crea la red. Docker elige la subred para no pisar la de casa ni otras
/// redes suyas; la pasarela se lee después al inspeccionarla.
pub(crate) fn network_request() -> NetworkCreateRequest {
    NetworkCreateRequest {
        name: JOB_NETWORK.to_owned(),
        driver: Some("bridge".to_owned()),
        internal: Some(false),
        attachable: Some(false),
        // Sin IPv6: el cortafuegos de la red de casa solo cubre IPv4 y por ahí se colaría.
        enable_ipv6: Some(false),
        options: Some(HashMap::from([
            (BRIDGE_NAME_OPTION.to_owned(), JOB_BRIDGE.to_owned()),
            // Dos jobs a la vez no se ven entre sí; las acciones de Docker comparten la pila de red
            // de su job (`container:<id>`), así que esto no las separa de él.
            (ICC_OPTION.to_owned(), "false".to_owned()),
        ])),
        labels: Some(HashMap::from([(
            crate::container::MANAGED_LABEL.to_owned(),
            "true".to_owned(),
        )])),
        ..Default::default()
    }
}

/// Comprueba que una red ya existente con el nombre de la de los jobs es la que crearía `lcr`.
/// Si alguien la creó a mano con otras opciones, mejor no correr nada que correr menos aislado.
pub(crate) fn check_network(network: &NetworkInspect) -> Result<Ipv4Addr, String> {
    if network.driver.as_deref() != Some("bridge") {
        return Err(format!(
            "it uses the `{}` driver instead of `bridge`",
            network.driver.as_deref().unwrap_or("unknown")
        ));
    }
    if network.internal == Some(true) {
        return Err("it is internal, so jobs would have no internet".to_owned());
    }
    if network.enable_ipv6 == Some(true) {
        return Err("it has IPv6 enabled".to_owned());
    }
    let options = network.options.as_ref();
    let option = |key: &str| {
        options
            .and_then(|options| options.get(key))
            .map(String::as_str)
    };
    if option(BRIDGE_NAME_OPTION) != Some(JOB_BRIDGE) {
        return Err(format!(
            "its bridge interface is `{}` instead of `{JOB_BRIDGE}`",
            option(BRIDGE_NAME_OPTION).unwrap_or("chosen by Docker")
        ));
    }
    if option(ICC_OPTION) != Some("false") {
        return Err("it lets containers talk to each other".to_owned());
    }
    ipv4_gateway(network.ipam.as_ref())
}

fn ipv4_gateway(ipam: Option<&Ipam>) -> Result<Ipv4Addr, String> {
    let gateways: Vec<&str> = ipam
        .and_then(|ipam| ipam.config.as_ref())
        .into_iter()
        .flatten()
        .filter_map(|config| config.gateway.as_deref())
        .collect();
    gateways
        .iter()
        .find_map(|gateway| gateway.parse::<Ipv4Addr>().ok())
        .ok_or_else(|| {
            if gateways.is_empty() {
                "it has no IPv4 gateway".to_owned()
            } else {
                format!("it has no IPv4 gateway (only {})", gateways.join(", "))
            }
        })
}

#[cfg(test)]
mod tests {
    use bollard::models::IpamConfig;

    use super::*;

    /// La red tal y como la devuelve Docker tras crearla con [`network_request`].
    fn created() -> NetworkInspect {
        let request = network_request();
        NetworkInspect {
            name: Some(request.name),
            driver: request.driver,
            internal: request.internal,
            enable_ipv6: request.enable_ipv6,
            options: request.options,
            ipam: Some(Ipam {
                config: Some(vec![IpamConfig {
                    subnet: Some("172.18.0.0/16".to_owned()),
                    gateway: Some("172.18.0.1".to_owned()),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn the_request_names_the_bridge_and_isolates_containers() {
        let request = network_request();
        assert_eq!(request.name, JOB_NETWORK);
        let options = request.options.expect("options");
        assert_eq!(options[BRIDGE_NAME_OPTION], JOB_BRIDGE);
        assert_eq!(options[ICC_OPTION], "false");
        assert_eq!(request.enable_ipv6, Some(false));
        assert!(JOB_BRIDGE.len() <= 15);
    }

    #[test]
    fn the_network_lcr_creates_passes_and_gives_its_gateway() {
        assert_eq!(check_network(&created()), Ok(Ipv4Addr::new(172, 18, 0, 1)));
    }

    #[test]
    fn a_network_made_by_hand_with_other_options_is_refused() {
        let mut icc = created();
        icc.options
            .as_mut()
            .expect("options")
            .insert(ICC_OPTION.to_owned(), "true".to_owned());
        assert_eq!(
            check_network(&icc),
            Err("it lets containers talk to each other".to_owned())
        );

        let mut bridge = created();
        bridge.options = None;
        assert_eq!(
            check_network(&bridge),
            Err("its bridge interface is `chosen by Docker` instead of `lcr0`".to_owned())
        );

        let mut internal = created();
        internal.internal = Some(true);
        assert!(check_network(&internal).is_err());

        let mut ipv6 = created();
        ipv6.enable_ipv6 = Some(true);
        assert_eq!(check_network(&ipv6), Err("it has IPv6 enabled".to_owned()));

        let mut overlay = created();
        overlay.driver = Some("overlay".to_owned());
        assert!(check_network(&overlay).is_err());
    }

    #[test]
    fn the_error_names_the_network() {
        let error = crate::ExecError::JobNetwork("it has IPv6 enabled".to_owned());
        assert!(error.to_string().contains(&format!("`{JOB_NETWORK}`")));
    }

    #[test]
    fn a_network_without_an_ipv4_gateway_is_refused() {
        let mut network = created();
        network.ipam = Some(Ipam {
            config: Some(vec![IpamConfig {
                gateway: Some("fd00::1".to_owned()),
                ..Default::default()
            }]),
            ..Default::default()
        });
        assert_eq!(
            check_network(&network),
            Err("it has no IPv4 gateway (only fd00::1)".to_owned())
        );
        network.ipam = None;
        assert_eq!(
            check_network(&network),
            Err("it has no IPv4 gateway".to_owned())
        );
    }
}
