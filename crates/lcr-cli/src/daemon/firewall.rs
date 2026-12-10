//! `lcr daemon firewall`: el cortafuegos de la red de los jobs (ADR 0025). lcr corre sin root, así
//! que solo escribe las reglas; las carga quien tiene `sudo`, a mano o con la unidad del sistema
//! que imprime `--unit`.

use std::io::IsTerminal;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use lcr_exec::JOB_BRIDGE;
use lcr_results::RESULTS_PORTS;

/// Tabla propia: no se mezcla con las de Docker y se borra entera sin tocar nada más.
pub const TABLE: &str = "lcr";

/// Nombre de la unidad del sistema: `systemctl status lcr-firewall`.
pub const UNIT_NAME: &str = "lcr-firewall.service";

/// Destinos que un job no alcanza a través del PC: redes privadas (la de casa, las de otros
/// contenedores), CGNAT (donde viven las IP de Tailscale), link-local, loopback, los rangos
/// reservados y multicast. Internet sigue abierto: los jobs bajan paquetes y acciones.
const BLOCKED_DESTINATIONS: [&str; 10] = [
    "0.0.0.0/8",
    "10.0.0.0/8",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "169.254.0.0/16",
    "172.16.0.0/12",
    "192.0.0.0/24",
    "192.168.0.0/16",
    "198.18.0.0/15",
    "224.0.0.0/3",
];

/// Dónde suele estar `nft`; la unidad necesita una ruta absoluta.
const NFT_CANDIDATES: [&str; 3] = ["/usr/sbin/nft", "/sbin/nft", "/usr/bin/nft"];

pub struct FirewallArgs {
    /// Imprimir la unidad de systemd que carga las reglas en cada arranque, en vez de las reglas.
    pub unit: bool,
}

/// Las reglas de nftables para lo que entra por `bridge` (la interfaz de la red de los jobs).
///
/// - `forward` (lo que el PC encamina): fuera las redes privadas, salvo DNS, que Docker puede
///   mandar desde la red del contenedor a los servidores del PC (el router, en casa).
/// - `input` (lo que va al propio PC, por cualquiera de sus IP, también la de casa o la de
///   Tailscale): solo los puertos del servicio de resultados.
///
/// Prioridad `filter - 1` para pasar antes que las cadenas de Docker; con política `accept` no se
/// le quita nada a Docker, solo se rechaza lo de los jobs. `reject` en vez de `drop` para que un
/// paso que lo intente falle al momento y no al agotar el tiempo. Empieza creando y borrando la
/// tabla para que cargarla dos veces no duplique reglas, y `nft -f` lo aplica todo o nada.
pub fn render_ruleset(bridge: &str, ports: &RangeInclusive<u16>) -> String {
    let blocked = BLOCKED_DESTINATIONS.join(", ");
    let ports = if ports.start() == ports.end() {
        ports.start().to_string()
    } else {
        format!("{}-{}", ports.start(), ports.end())
    };
    format!(
        "# lcr: firewall for the network of the jobs (interface {bridge}), see ADR 0025.
# Load it as root with `nft -f`; remove it with `nft delete table inet {TABLE}`.
add table inet {TABLE}
delete table inet {TABLE}
table inet {TABLE} {{
    chain forward {{
        type filter hook forward priority filter - 1; policy accept;
        iifname \"{bridge}\" ct state established,related accept
        iifname \"{bridge}\" meta nfproto ipv6 counter drop
        iifname \"{bridge}\" meta l4proto {{ tcp, udp }} th dport 53 accept
        iifname \"{bridge}\" ip daddr {{ {blocked} }} counter reject with icmpx admin-prohibited
    }}
    chain input {{
        type filter hook input priority filter - 1; policy accept;
        iifname \"{bridge}\" ct state established,related accept
        iifname \"{bridge}\" tcp dport {ports} accept
        iifname \"{bridge}\" counter reject with icmpx admin-prohibited
    }}
}}
"
    )
}

/// La unidad del sistema que carga `ruleset` al arrancar y lo quita al pararse. Las reglas van
/// dentro (`StandardInputText`) para que no haga falta otro fichero en `/etc`.
pub fn render_unit(nft: &Path, ruleset: &str) -> Result<String, String> {
    let nft = nft
        .to_str()
        .filter(|text| nft.is_absolute() && !text.contains(char::is_whitespace))
        .ok_or_else(|| format!("{}: systemd needs a plain absolute path", nft.display()))?;
    let mut input = String::new();
    for line in ruleset.lines() {
        // Un `StandardInputText=` vacío borra lo anterior, y systemd resuelve `%` y `\`.
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.contains(['%', '\\']) {
            return Err(format!("`{line}` cannot go into a unit file as is"));
        }
        input.push_str("StandardInputText=");
        input.push_str(line);
        input.push('\n');
    }
    // Antes de Docker: así ningún contenedor arranca en `lcr0` sin las reglas puestas. La tabla
    // es propia, así que no choca con la de Docker aunque se cargue antes.
    Ok(format!(
        "[Unit]
Description=local-ci-runner: firewall for the network of the jobs
Documentation=https://github.com/juanmmm21/local-ci-runner
Before=docker.service network-pre.target
Wants=network-pre.target

[Service]
Type=oneshot
RemainAfterExit=yes
StandardInput=data
{input}ExecStart={nft} -f -
ExecStop={nft} delete table inet {TABLE}

[Install]
WantedBy=multi-user.target
"
    ))
}

/// `nft` del sistema, o la ruta habitual si no está instalado (la unidad avisará al arrancar).
fn find_nft() -> PathBuf {
    NFT_CANDIDATES
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from(NFT_CANDIDATES[0]))
}

pub fn firewall_command(args: &FirewallArgs) -> Result<(), String> {
    let ruleset = render_ruleset(JOB_BRIDGE, &RESULTS_PORTS);
    if args.unit {
        print!("{}", render_unit(&find_nft(), &ruleset)?);
        // Solo si la unidad sale por pantalla: con `| sudo tee` el aviso se mezclaba con la
        // petición de contraseña y parecía que el comando se había quedado colgado.
        if std::io::stdout().is_terminal() {
            eprintln!(
                "save it as /etc/systemd/system/{UNIT_NAME} and start it with \
                 `sudo systemctl daemon-reload && sudo systemctl enable --now {UNIT_NAME}`"
            );
        }
    } else {
        print!("{ruleset}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ruleset_only_opens_the_results_ports_to_the_jobs() {
        let rules = render_ruleset("lcr0", &(47100..=47109));
        assert!(rules.starts_with("# lcr: firewall"));
        assert!(rules.contains("add table inet lcr\ndelete table inet lcr\ntable inet lcr {"));
        assert!(rules.contains("iifname \"lcr0\" tcp dport 47100-47109 accept"));
        assert!(rules.contains("iifname \"lcr0\" counter reject with icmpx admin-prohibited"));
        assert!(rules.contains("192.168.0.0/16"));
        assert!(rules.contains("100.64.0.0/10"));
        assert_eq!(
            rules.matches("priority filter - 1; policy accept;").count(),
            2
        );
        // Las respuestas y el DNS van antes que los rechazos.
        let established = rules.find("ct state established,related accept");
        let dns = rules.find("th dport 53 accept");
        let reject = rules.find("ip daddr");
        assert!(established < dns && dns < reject);

        let single = render_ruleset("lcr0", &(47100..=47100));
        assert!(single.contains("tcp dport 47100 accept"));
    }

    #[test]
    fn the_unit_carries_the_rules_without_comments_or_blank_lines() {
        let rules = render_ruleset("lcr0", &RESULTS_PORTS);
        let unit = render_unit(Path::new("/usr/sbin/nft"), &rules).unwrap();
        assert!(unit.contains("ExecStart=/usr/sbin/nft -f -\n"));
        assert!(unit.contains("ExecStop=/usr/sbin/nft delete table inet lcr\n"));
        assert!(unit.contains("StandardInputText=table inet lcr {\n"));
        assert!(unit.contains("StandardInputText=iifname \"lcr0\" tcp dport 47100-47109 accept\n"));
        assert!(!unit.contains("StandardInputText=#"));
        assert!(!unit.contains("StandardInputText=\n"));
        assert!(unit.contains("Before=docker.service"));
        let lines = rules
            .lines()
            .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
            .count();
        assert_eq!(unit.matches("StandardInputText=").count(), lines);
    }

    #[test]
    fn the_unit_refuses_paths_and_rules_systemd_would_rewrite() {
        assert!(render_unit(Path::new("nft"), "table inet lcr").is_err());
        assert!(render_unit(Path::new("/opt/my tools/nft"), "table inet lcr").is_err());
        assert!(render_unit(Path::new("/usr/sbin/nft"), "add rule %i").is_err());
        assert!(render_unit(Path::new("/usr/sbin/nft"), "# 100% fine\ntable inet lcr").is_ok());
    }
}
