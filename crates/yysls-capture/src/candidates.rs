//! Single-interface/single-connection candidate selection, BPF filter generation,
//! tiering, and hint matching matching `modules/acquisition/connection-candidates.cjs`.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::Ipv4Addr;
use yysls_memory::win_process::{DiscoveredGame, TcpFlow, UdpEndpoint};

use crate::kcp_stream::{KcpEndpoint, KcpEnvelope, ParsedUdpPacket};

fn is_loopback_v4(addr: &str) -> bool {
    addr.parse::<Ipv4Addr>()
        .map(|ip| ip.octets()[0] == 127)
        .unwrap_or(false)
}

fn validate_endpoint(addr: &str, port: u16) -> Result<Ipv4Addr> {
    let ip: Ipv4Addr = addr
        .parse()
        .map_err(|_| anyhow::anyhow!("Invalid game endpoint IP: {addr}"))?;
    if port == 0 {
        bail!("Invalid game endpoint port: 0");
    }
    Ok(ip)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KcpRelay {
    pub address: String,
    pub port: u16,
    pub client_address: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport")]
pub enum ConnectionCandidate {
    #[serde(rename = "tcp")]
    Tcp {
        flow: TcpFlow,
        interface: String,
        #[serde(default)]
        pppoe: bool,
    },
    #[serde(rename = "kcp")]
    Kcp {
        interface: String,
        endpoint: UdpEndpoint,
        remote: KcpEndpoint,
        envelope: KcpEnvelope,
        relay: Option<KcpRelay>,
        #[serde(default)]
        pppoe: bool,
    },
}

impl ConnectionCandidate {
    pub fn interface(&self) -> &str {
        match self {
            Self::Tcp { interface, .. } | Self::Kcp { interface, .. } => interface,
        }
    }

    pub fn is_pppoe(&self) -> bool {
        match self {
            Self::Tcp { pppoe, .. } | Self::Kcp { pppoe, .. } => *pppoe,
        }
    }

    pub fn tier(&self) -> u8 {
        match self {
            Self::Kcp { envelope, .. } => match envelope {
                KcpEnvelope::Direct => 0,
                KcpEnvelope::UuIpv4 => 2,
            },
            Self::Tcp { flow, .. } => {
                if is_loopback_v4(&flow.server_address) {
                    2
                } else if matches!(flow.server_port, 80 | 443) {
                    1
                } else {
                    0
                }
            }
        }
    }

    pub fn key(&self) -> String {
        match self {
            Self::Tcp {
                flow, interface, ..
            } => serde_json::json!([
                "tcp",
                interface.to_ascii_lowercase(),
                [
                    flow.client_address,
                    flow.client_port,
                    flow.server_address,
                    flow.server_port
                ]
            ])
            .to_string(),
            Self::Kcp {
                interface,
                endpoint,
                remote,
                envelope,
                relay,
                ..
            } => serde_json::json!([
                "kcp",
                interface.to_ascii_lowercase(),
                [
                    envelope.as_str(),
                    endpoint.client_address,
                    endpoint.client_port,
                    remote.address,
                    remote.port,
                    relay.as_ref().map(|r| r.address.as_str()),
                    relay.as_ref().map(|r| r.port),
                    relay.as_ref().map(|r| r.client_address.as_str()),
                ]
            ])
            .to_string(),
        }
    }

    pub fn capture_filter(&self) -> Result<String> {
        let base = match self {
            Self::Tcp { flow, .. } => {
                validate_endpoint(&flow.server_address, flow.server_port)?;
                validate_endpoint(&flow.client_address, flow.client_port)?;
                format!(
                    "tcp and src host {} and src port {} and dst host {} and dst port {}",
                    flow.server_address, flow.server_port, flow.client_address, flow.client_port
                )
            }
            Self::Kcp {
                endpoint,
                remote,
                envelope,
                relay,
                ..
            } => {
                let r_ip = validate_endpoint(&remote.address, remote.port)?;
                validate_endpoint(&endpoint.client_address, endpoint.client_port)?;
                match envelope {
                    KcpEnvelope::UuIpv4 => {
                        let p = relay
                            .as_ref()
                            .ok_or_else(|| anyhow::anyhow!("Missing KCP relay"))?;
                        validate_endpoint(&p.address, p.port)?;
                        if !is_loopback_v4(&p.address) || !is_loopback_v4(&p.client_address) {
                            bail!("Relay must be a game-owned loopback peer");
                        }
                        let ip_hex = format!("{:x}", u32::from_be_bytes(r_ip.octets()));
                        format!(
                            "udp and src host {} and src port {} and dst host {} and dst port {} and udp[8:4] = 0 and udp[12:4] = 0x{} and udp[16:2] = {}",
                            p.address,
                            p.port,
                            p.client_address,
                            endpoint.client_port,
                            ip_hex,
                            remote.port
                        )
                    }
                    KcpEnvelope::Direct => {
                        let dst_host = if endpoint.client_address == "0.0.0.0" {
                            String::new()
                        } else {
                            format!(" and dst host {}", endpoint.client_address)
                        };
                        format!(
                            "udp and src host {} and src port {} and dst port {}{}",
                            remote.address, remote.port, endpoint.client_port, dst_host
                        )
                    }
                }
            }
        };
        if self.is_pppoe() {
            Ok(format!("pppoes and ({base})"))
        } else {
            Ok(base)
        }
    }

    pub fn packet_matches_udp(&self, p: &ParsedUdpPacket) -> bool {
        let Self::Kcp {
            endpoint,
            remote,
            envelope,
            relay,
            ..
        } = self
        else {
            return false;
        };
        if p.iface != 0 || p.envelope != *envelope || p.dport != endpoint.client_port {
            return false;
        }
        if endpoint.client_address != "0.0.0.0" && p.dst != endpoint.client_address {
            return false;
        }
        match envelope {
            KcpEnvelope::Direct => p.src == remote.address && p.sport == remote.port,
            KcpEnvelope::UuIpv4 => relay.as_ref().is_some_and(|r| {
                p.src == r.address && p.sport == r.port && p.dst == r.client_address
            }),
        }
    }
}

pub fn build_candidates(
    game: &DiscoveredGame,
    transport_protocol: &str,
    kcp_remote: Option<&KcpEndpoint>,
) -> Result<Vec<ConnectionCandidate>> {
    let mut dedup: BTreeMap<String, ConnectionCandidate> = BTreeMap::new();
    if transport_protocol.eq_ignore_ascii_case("KCP") {
        let remote = kcp_remote.ok_or_else(|| anyhow::anyhow!("Invalid game endpoint"))?;
        validate_endpoint(&remote.address, remote.port)?;
        for ep in &game.udp_endpoints {
            validate_endpoint(&ep.client_address, ep.client_port)?;
            for f in &game.flows {
                if is_loopback_v4(&f.server_address)
                    && is_loopback_v4(&f.client_address)
                    && (ep.client_address == "0.0.0.0" || ep.client_address == f.client_address)
                {
                    validate_endpoint(&f.server_address, f.server_port)?;
                    let c = ConnectionCandidate::Kcp {
                        interface: r"\Device\NPF_Loopback".into(),
                        endpoint: ep.clone(),
                        remote: remote.clone(),
                        envelope: KcpEnvelope::UuIpv4,
                        relay: Some(KcpRelay {
                            address: f.server_address.clone(),
                            port: f.server_port,
                            client_address: f.client_address.clone(),
                        }),
                        pppoe: false,
                    };
                    dedup.entry(c.key()).or_insert(c);
                }
            }
            for r in &game.udp_routes {
                if r.endpoint.client_address == ep.client_address
                    && r.endpoint.client_port == ep.client_port
                {
                    let c = ConnectionCandidate::Kcp {
                        interface: r.interface.clone(),
                        endpoint: ep.clone(),
                        remote: remote.clone(),
                        envelope: KcpEnvelope::Direct,
                        relay: None,
                        pppoe: r.method == "pppoe-ethernet",
                    };
                    dedup.entry(c.key()).or_insert(c);
                }
            }
        }
    } else {
        for flow in &game.flows {
            validate_endpoint(&flow.server_address, flow.server_port)?;
            validate_endpoint(&flow.client_address, flow.client_port)?;
            let matching_ifaces: HashSet<&str> = game
                .interface_selection
                .iter()
                .filter(|r| &r.flow == flow)
                .map(|r| r.interface.as_str())
                .collect();
            if matching_ifaces.len() == 1 {
                let chosen = game
                    .interface_selection
                    .iter()
                    .find(|r| &r.flow == flow)
                    .unwrap();
                let c = ConnectionCandidate::Tcp {
                    flow: flow.clone(),
                    interface: chosen.interface.clone(),
                    pppoe: chosen.method == "pppoe-ethernet",
                };
                dedup.entry(c.key()).or_insert(c);
            }
        }
    }
    Ok(dedup.into_values().collect())
}

pub fn still_bound(game: &DiscoveredGame, candidate: &ConnectionCandidate) -> bool {
    match candidate {
        ConnectionCandidate::Kcp { endpoint, .. } => game.udp_endpoints.iter().any(|e| {
            e.client_address == endpoint.client_address && e.client_port == endpoint.client_port
        }),
        ConnectionCandidate::Tcp { flow, .. } => game.flows.iter().any(|f| f == flow),
    }
}

#[derive(Debug, Clone)]
pub struct SelectedCandidate {
    pub candidate: ConnectionCandidate,
    pub attempts: u32,
    pub preferred: bool,
    pub tier: u8,
}

#[derive(Default)]
pub struct CandidateSelector {
    context: Option<String>,
    pending: Vec<String>,
    seen: HashSet<String>,
    attempts: HashMap<String, u32>,
}

impl CandidateSelector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn next(
        &mut self,
        list: &[ConnectionCandidate],
        context: &str,
        preferred_key: Option<&str>,
    ) -> Option<SelectedCandidate> {
        if self.context.as_deref() != Some(context) {
            self.context = Some(context.to_string());
            self.pending.clear();
            self.seen.clear();
            self.attempts.clear();
        }
        let current: HashMap<String, &ConnectionCandidate> =
            list.iter().map(|c| (c.key(), c)).collect();
        self.pending.retain(|k| current.contains_key(k));
        self.attempts.retain(|k, _| current.contains_key(k));
        self.seen.retain(|k| current.contains_key(k));

        let queued: HashSet<String> = self.pending.iter().cloned().collect();
        let mut additions: Vec<String> = current
            .keys()
            .filter(|k| !queued.contains(*k) && !self.seen.contains(*k))
            .cloned()
            .collect();
        additions.sort();
        self.pending.extend(additions);

        if self.pending.is_empty() {
            self.seen.clear();
            let mut all: Vec<String> = current.keys().cloned().collect();
            all.sort();
            self.pending = all;
        }

        self.pending.sort_by(|a, b| {
            let ta = current[a].tier();
            let tb = current[b].tier();
            ta.cmp(&tb).then_with(|| {
                let pa = preferred_key == Some(a.as_str());
                let pb = preferred_key == Some(b.as_str());
                pb.cmp(&pa)
            })
        });

        let key = if self.pending.is_empty() {
            return None;
        } else {
            self.pending.remove(0)
        };
        self.seen.insert(key.clone());
        let attempts = *self
            .attempts
            .entry(key.clone())
            .and_modify(|v| *v += 1)
            .or_insert(1);
        let candidate = (*current[&key]).clone();
        let tier = candidate.tier();
        Some(SelectedCandidate {
            candidate,
            attempts,
            preferred: preferred_key == Some(key.as_str()),
            tier,
        })
    }
}
