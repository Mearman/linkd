#![forbid(unsafe_code)]
//! Fabric `UnderlayDiscovery` adapter over `link-core` physical interface inventories,
//! endpoint-local EWMA probes, and implicit `/56` / `< 2 ms` / ECN topology inference.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use async_trait::async_trait;
use fabric_schema::clock::BootTime;
use fabric_schema::identity::HostId;
use fabric_schema::resources::{EdgeLinkMetrics, LinkCostClass, PairwiseLinkTier};
use fabric_traits::{
    FabricError, FabricResult, LinkEvent, LinkEventKind, TopologyInference, TransitRoute,
    UnderlayDiscovery, UnderlayMedium, UnderlayPath,
};
use link_core::{Inventory, Medium};
use tokio::sync::Mutex;

const EWMA_ALPHA: f64 = 0.25;

#[derive(Debug, Clone)]
pub struct EdgeProbeSample {
    pub tier: PairwiseLinkTier,
    pub bw_up_bps: u64,
    pub bw_down_bps: u64,
    pub rtt_ms: f64,
    pub bufferbloat_ms: f64,
    pub pmtu_bytes: u16,
    pub cost_class: LinkCostClass,
    pub remote_wan_flow_bytes: u64,
    pub ecn_congested: bool,
}

#[derive(Debug, Clone)]
pub struct ReflexiveObservation {
    pub observed_ipv6_prefix_56: Option<String>,
    pub asn: Option<u32>,
    pub ecn_onset: bool,
}

#[derive(Debug, Default)]
struct HostState {
    inventory: Inventory,
    reflexive: Option<ReflexiveObservation>,
}

/// Endpoint-local `UnderlayDiscovery` engine backed by `link-core` physical link state.
///
/// Link events are stamped with [`BootTime::now`]. On Apple hosts that reads the slewed `CLOCK_MONOTONIC` until the hosting binary calls `fabric_schema::clock::register_clock_source`, which belongs to that binary because this crate forbids `unsafe` and cannot read `CLOCK_MONOTONIC_RAW` itself.
#[derive(Debug, Default)]
pub struct LinkdUnderlayDiscovery {
    hosts: Mutex<BTreeMap<HostId, HostState>>,
    edges: Mutex<BTreeMap<(HostId, HostId), EdgeLinkMetrics>>,
    events: Mutex<Vec<LinkEvent>>,
}

impl LinkdUnderlayDiscovery {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces a host's physical link inventory with one from `link-core` and queues a link event for
    /// each interface that came up or went down, which [`UnderlayDiscovery::subscribe_link_events`]
    /// returns.
    ///
    /// An interface is up while the host's inventory lists it with carrier. The inventory is the whole
    /// of what the host has, so an interface that is absent, such as an unplugged adapter, is down:
    ///
    /// - [`LinkEventKind::Down`] when it was up and has now lost its carrier or left the inventory.
    /// - [`LinkEventKind::Up`] when it was not up and now is, also when it returns.
    /// - No event when that did not change, so an interface that was never up leaves without one.
    ///
    /// The events of one call have the `Down` ones first, each kind in the order of the interfaces'
    /// names. A host's first inventory is compared with an empty one.
    pub async fn update_inventory(&self, host_id: HostId, inventory: Inventory) {
        let mut new_events = Vec::new();
        {
            let mut hosts = self.hosts.lock().await;
            let was_up = hosts
                .get(&host_id)
                .map(|host| interfaces_up(&host.inventory))
                .unwrap_or_default();
            let is_up = interfaces_up(&inventory);
            for (names, kind) in [
                (was_up.difference(&is_up), LinkEventKind::Down),
                (is_up.difference(&was_up), LinkEventKind::Up),
            ] {
                new_events.extend(names.map(|name| LinkEvent {
                    underlay_id: (*name).to_owned(),
                    kind,
                    observed_at_boot: BootTime::now(),
                }));
            }
            hosts.entry(host_id).or_default().inventory = inventory;
        }
        if !new_events.is_empty() {
            self.events.lock().await.extend(new_events);
        }
    }

    /// Record a host's reflexive `/56` / ASN / ECN observation for implicit domain inference.
    pub async fn record_reflexive(&self, host_id: HostId, obs: ReflexiveObservation) {
        let mut hosts = self.hosts.lock().await;
        hosts.entry(host_id).or_default().reflexive = Some(obs);
    }

    /// Feed a directional point-to-point probe sample into EWMA edge metrics (zero $O(N^2)$ gossip).
    pub async fn ingest_probe(&self, src: HostId, dst: HostId, sample: EdgeProbeSample) {
        let mut evs = Vec::new();
        {
            let mut edges = self.edges.lock().await;
            match edges.get_mut(&(src, dst)) {
                None => {
                    edges.insert(
                        (src, dst),
                        EdgeLinkMetrics {
                            src_host_id: src.0,
                            dst_host_id: dst.0,
                            pairwise_link_tier: sample.tier,
                            bw_up_bps: sample.bw_up_bps,
                            bw_down_bps: sample.bw_down_bps,
                            p95_rtt_ms: sample.rtt_ms,
                            bufferbloat_ms: sample.bufferbloat_ms,
                            pmtu_bytes: sample.pmtu_bytes,
                            link_cost_class: sample.cost_class,
                            remote_wan_flow_bytes: sample.remote_wan_flow_bytes,
                        },
                    );
                }
                Some(cur) => {
                    cur.pairwise_link_tier = sample.tier;
                    cur.bw_up_bps = ewma_u64(cur.bw_up_bps, sample.bw_up_bps);
                    cur.bw_down_bps = ewma_u64(cur.bw_down_bps, sample.bw_down_bps);
                    cur.p95_rtt_ms = ewma_f64(cur.p95_rtt_ms, sample.rtt_ms);
                    cur.bufferbloat_ms = ewma_f64(cur.bufferbloat_ms, sample.bufferbloat_ms);
                    cur.link_cost_class = sample.cost_class;
                    cur.remote_wan_flow_bytes = cur
                        .remote_wan_flow_bytes
                        .saturating_add(sample.remote_wan_flow_bytes);
                    if cur.pmtu_bytes != sample.pmtu_bytes {
                        cur.pmtu_bytes = sample.pmtu_bytes;
                        evs.push(LinkEvent {
                            underlay_id: format!("edge-pmtu-{}", sample.pmtu_bytes),
                            kind: LinkEventKind::PmtuChanged(sample.pmtu_bytes),
                            observed_at_boot: BootTime::now(),
                        });
                    }
                }
            }
        }
        if sample.ecn_congested {
            evs.push(LinkEvent {
                underlay_id: "wan-ecn".into(),
                kind: LinkEventKind::DegradedEcn,
                observed_at_boot: BootTime::now(),
            });
        }
        if !evs.is_empty() {
            self.events.lock().await.extend(evs);
        }
    }

    /// Ingest a macOS inventory into `UnderlayDiscovery`, recording a low-latency
    /// `ThunderboltUsb4` (`9000` MTU) edge to `peer_id` when a Thunderbolt link has carrier. The
    /// medium comes from the backend: a `bridge*` name alone is also what a VM bridge has.
    pub async fn ingest_darwin_bridge_inventory(
        &self,
        host_id: HostId,
        peer_id: Option<HostId>,
        inventory: Inventory,
    ) {
        let thunderbolt_up = inventory
            .interfaces
            .iter()
            .any(|i| i.carrier && i.medium == Some(Medium::Thunderbolt));
        self.update_inventory(host_id, inventory).await;
        if thunderbolt_up && let Some(dst) = peer_id {
            self.ingest_probe(
                host_id,
                dst,
                EdgeProbeSample {
                    tier: UnderlayMedium::Thunderbolt.link_tier(),
                    bw_up_bps: 40_000_000_000,
                    bw_down_bps: 40_000_000_000,
                    rtt_ms: 0.3,
                    bufferbloat_ms: 0.1,
                    pmtu_bytes: 9000,
                    cost_class: LinkCostClass::LocalBusFree,
                    remote_wan_flow_bytes: 0,
                    ecn_congested: false,
                },
            )
            .await;
        }
    }

    /// Probe live macOS `Thunderbolt Bridge` + wired USB/NCM links via `link_macos::MacBackend`.
    #[cfg(target_os = "macos")]
    pub async fn probe_macos_thunderbolt_bridge(
        &self,
        host_id: HostId,
    ) -> FabricResult<Vec<UnderlayPath>> {
        use link_core::reconcile::Backend;
        let inv = link_macos::MacBackend::new(OsSystem)
            .inventory()
            .map_err(|e| FabricError::Transport(format!("macOS backend inventory: {e:?}")))?;
        self.ingest_darwin_bridge_inventory(host_id, None, inv)
            .await;
        self.discover_underlays(host_id).await
    }

    /// Probe live Linux direct links and `linkd`-owned routes via `link_linux::LinuxBackend`.
    #[cfg(target_os = "linux")]
    pub async fn probe_linux_direct_links(
        &self,
        host_id: HostId,
        machine_name: &str,
    ) -> FabricResult<Vec<UnderlayPath>> {
        use link_core::reconcile::Backend;
        let inv = link_linux::LinuxBackend::new(OsSystem, machine_name)
            .inventory()
            .map_err(|e| FabricError::Transport(format!("Linux backend inventory: {e:?}")))?;
        self.update_inventory(host_id, inv).await;
        self.discover_underlays(host_id).await
    }

    /// Read-only cross-platform probe of the local direct-link underlays, each with the
    /// `linkd`-owned `/32` transit routes that leave through it.
    pub async fn probe_local_underlays(
        &self,
        host_id: HostId,
        machine_name: &str,
    ) -> FabricResult<Vec<UnderlayPath>> {
        #[cfg(target_os = "macos")]
        {
            let _ = machine_name;
            self.probe_macos_thunderbolt_bridge(host_id).await
        }
        #[cfg(target_os = "linux")]
        {
            self.probe_linux_direct_links(host_id, machine_name).await
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (host_id, machine_name);
            Ok(Vec::new())
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
struct OsSystem;

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl link_core::system::System for OsSystem {
    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn write(&mut self, path: &str, contents: &str) -> Result<(), String> {
        std::fs::write(path, contents).map_err(|e| format!("write {path}: {e}"))
    }

    fn run(&mut self, argv: &[&str]) -> Result<String, String> {
        let Some((prog, rest)) = argv.split_first() else {
            return Err("empty command".into());
        };
        let out = match std::process::Command::new(prog).args(rest).output() {
            Ok(o) => o,
            Err(e) if *prog == "nmcli" && e.kind() == std::io::ErrorKind::NotFound => {
                // Headless Linux hosts without NetworkManager have no nmcli-managed links.
                return Ok(String::new());
            }
            Err(e) => return Err(format!("run {prog}: {e}")),
        };
        if !out.status.success() {
            if *prog == "nmcli" {
                return Ok(String::new());
            }
            return Err(format!(
                "{prog} exited with {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// The names of the interfaces an inventory lists with carrier.
fn interfaces_up(inventory: &Inventory) -> BTreeSet<&str> {
    inventory
        .interfaces
        .iter()
        .filter(|interface| interface.carrier)
        .map(|interface| interface.name.as_str())
        .collect()
}

fn ewma_f64(prev: f64, sample: f64) -> f64 {
    prev * (1.0 - EWMA_ALPHA) + sample * EWMA_ALPHA
}

fn ewma_u64(prev: u64, sample: u64) -> u64 {
    let blended = ewma_f64(prev as f64, sample as f64);
    blended.round().max(0.0) as u64
}

fn underlay_medium(medium: Medium) -> UnderlayMedium {
    match medium {
        Medium::Thunderbolt => UnderlayMedium::Thunderbolt,
        Medium::UsbNcm => UnderlayMedium::UsbNcm,
        Medium::DirectEthernet => UnderlayMedium::DirectEthernet,
        Medium::Lan => UnderlayMedium::Lan,
        Medium::Wifi => UnderlayMedium::Wifi,
    }
}

fn medium_mtu(medium: Option<Medium>) -> u16 {
    match medium {
        Some(Medium::Thunderbolt | Medium::DirectEthernet) => 9000,
        Some(Medium::UsbNcm) => 4096,
        Some(Medium::Lan | Medium::Wifi) | None => 1500,
    }
}

#[async_trait]
impl UnderlayDiscovery for LinkdUnderlayDiscovery {
    async fn discover_underlays(&self, host_id: HostId) -> FabricResult<Vec<UnderlayPath>> {
        let hosts = self.hosts.lock().await;
        let state = hosts
            .get(&host_id)
            .ok_or_else(|| FabricError::NotFound("host inventory absent".into()))?;
        let mut paths = Vec::new();
        for iface in &state.inventory.interfaces {
            if !iface.carrier {
                continue;
            }
            let local_addr = iface
                .address
                .map(|(a, _)| IpAddr::V4(a.ip))
                .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
            paths.push(UnderlayPath {
                underlay_id: iface.name.clone(),
                interface_name: iface.name.clone(),
                medium: iface.medium.map(underlay_medium),
                local_addr,
                mtu: medium_mtu(iface.medium),
                transit_routes: state
                    .inventory
                    .routes
                    .iter()
                    // A route to the neighbour's own address leads through no one, and one under a
                    // spread route says nothing that the spread route does not.
                    .filter(|r| {
                        r.interface == iface.name
                            && !r.is_on_link()
                            && !state
                                .inventory
                                .spread
                                .iter()
                                .any(|spread| spread.destination == r.destination)
                    })
                    .map(|r| TransitRoute {
                        destination: r.destination,
                        via: r.via,
                    })
                    // A spread route leaves through every cable it has a next hop on, so each
                    // of those underlays carries it, unless it leads to the neighbour itself.
                    .chain(
                        state
                            .inventory
                            .spread
                            .iter()
                            .filter(|route| {
                                route.hops.iter().all(|hop| hop.via != route.destination)
                            })
                            .flat_map(|route| {
                                route
                                    .hops
                                    .iter()
                                    .filter(|hop| hop.interface == iface.name)
                                    .map(|hop| TransitRoute {
                                        destination: route.destination,
                                        via: hop.via,
                                    })
                            }),
                    )
                    .collect(),
            });
        }
        Ok(paths)
    }

    async fn measure_edge_metrics(
        &self,
        src: HostId,
        dst: HostId,
    ) -> FabricResult<EdgeLinkMetrics> {
        let edges = self.edges.lock().await;
        edges
            .get(&(src, dst))
            .cloned()
            .ok_or_else(|| FabricError::NotFound("edge metrics unavailable".into()))
    }

    async fn subscribe_link_events(&self) -> FabricResult<Vec<LinkEvent>> {
        let mut guard = self.events.lock().await;
        Ok(std::mem::take(&mut *guard))
    }

    async fn infer_topology_domains(&self, host_id: HostId) -> FabricResult<TopologyInference> {
        let hosts = self.hosts.lock().await;
        let edges = self.edges.lock().await;

        let host_state = hosts.get(&host_id);
        let reflexive = host_state.and_then(|s| s.reflexive.as_ref());

        // Fast direct LAN/Thunderbolt adjacency (< 2 ms RTT) implies colocated site domain.
        let low_latency_local = edges.iter().any(|((src, _), m)| {
            *src == host_id
                && matches!(
                    m.pairwise_link_tier,
                    PairwiseLinkTier::ThunderboltUsb4 | PairwiseLinkTier::LanDirect
                )
                && m.p95_rtt_ms < 2.0
        });

        let prefix56 = reflexive.and_then(|r| r.observed_ipv6_prefix_56.clone());
        let asn = reflexive.and_then(|r| r.asn);
        let ecn = reflexive.is_some_and(|r| r.ecn_onset);

        let inferred_site = if low_latency_local {
            prefix56
                .as_deref()
                .map(|p| format!("site-local-{p}"))
                .unwrap_or_else(|| "site-direct-sub2ms".into())
        } else if let Some(ref p) = prefix56 {
            format!("site-prefix-{p}")
        } else {
            "site-unknown".into()
        };

        let shared_domain_id = prefix56.as_ref().map(|p| {
            if ecn {
                format!("wan-ecn:{p}")
            } else {
                format!("wan:{p}")
            }
        });

        Ok(TopologyInference {
            inferred_site,
            inferred_asn: asn,
            shared_domain_id,
            observed_prefix_56: prefix56,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use link_core::{Address, AddressSource, Interface, RouteEntry};

    use super::*;

    #[tokio::test]
    async fn underlay_discovery_tiers_ewma_topology_and_events() {
        let disc = LinkdUnderlayDiscovery::new();
        let h1 = HostId([1u8; 32]);
        let h2 = HostId([2u8; 32]);

        disc.update_inventory(
            h1,
            Inventory {
                interfaces: vec![
                    Interface {
                        name: "tb0".into(),
                        medium: Some(Medium::Thunderbolt),
                        carrier: true,
                        address: Some((
                            Address {
                                ip: Ipv4Addr::new(169, 254, 1, 1),
                                prefix: 16,
                            },
                            AddressSource::Automatic,
                        )),
                        default_route: false,
                        speed_mbps: Some(40_000),
                        manager_owned: false,
                    },
                    Interface {
                        name: "wlan0".into(),
                        medium: None,
                        carrier: true,
                        address: Some((
                            Address {
                                ip: Ipv4Addr::new(203, 0, 113, 20),
                                prefix: 24,
                            },
                            AddressSource::Automatic,
                        )),
                        default_route: true,
                        speed_mbps: Some(600),
                        manager_owned: true,
                    },
                ],
                ..Inventory::default()
            },
        )
        .await;

        let underlays = disc.discover_underlays(h1).await.unwrap();
        assert_eq!(underlays.len(), 2);
        assert_eq!(underlays[0].medium, Some(UnderlayMedium::Thunderbolt));
        assert!(underlays[0].is_link_local_cable());
        assert_eq!(underlays[0].mtu, 9000);
        assert_eq!(underlays[1].medium, None);

        // Two probes verify EWMA smoothing + PMTU change event.
        disc.ingest_probe(
            h1,
            h2,
            EdgeProbeSample {
                tier: PairwiseLinkTier::ThunderboltUsb4,
                bw_up_bps: 20_000_000_000,
                bw_down_bps: 20_000_000_000,
                rtt_ms: 0.4,
                bufferbloat_ms: 0.1,
                pmtu_bytes: 9000,
                cost_class: LinkCostClass::LocalBusFree,
                remote_wan_flow_bytes: 0,
                ecn_congested: false,
            },
        )
        .await;
        disc.ingest_probe(
            h1,
            h2,
            EdgeProbeSample {
                tier: PairwiseLinkTier::ThunderboltUsb4,
                bw_up_bps: 16_000_000_000,
                bw_down_bps: 16_000_000_000,
                rtt_ms: 0.8,
                bufferbloat_ms: 0.5,
                pmtu_bytes: 1500,
                cost_class: LinkCostClass::LocalBusFree,
                remote_wan_flow_bytes: 0,
                ecn_congested: true,
            },
        )
        .await;

        let edge = disc.measure_edge_metrics(h1, h2).await.unwrap();
        assert_eq!(edge.pairwise_link_tier, PairwiseLinkTier::ThunderboltUsb4);
        assert!((edge.p95_rtt_ms - 0.5).abs() < 0.01);
        assert_eq!(edge.pmtu_bytes, 1500);

        disc.record_reflexive(
            h1,
            ReflexiveObservation {
                observed_ipv6_prefix_56: Some("2001:db8:42::/56".into()),
                asn: Some(64512),
                ecn_onset: true,
            },
        )
        .await;
        let topo = disc.infer_topology_domains(h1).await.unwrap();
        assert_eq!(topo.inferred_site, "site-local-2001:db8:42::/56");
        assert_eq!(topo.inferred_asn, Some(64512));
        assert_eq!(
            topo.shared_domain_id.as_deref(),
            Some("wan-ecn:2001:db8:42::/56")
        );

        let events = disc.subscribe_link_events().await.unwrap();
        assert!(events.iter().any(|e| e.kind == LinkEventKind::Up));
        assert!(
            events
                .iter()
                .any(|e| e.kind == LinkEventKind::PmtuChanged(1500))
        );
        assert!(events.iter().any(|e| e.kind == LinkEventKind::DegradedEcn));
    }

    /// Gives a host an inventory of interfaces, each with or without carrier, and returns the link
    /// events that causes.
    async fn link_events(
        disc: &LinkdUnderlayDiscovery,
        host: HostId,
        interfaces: &[(&str, bool)],
    ) -> Vec<(String, LinkEventKind)> {
        let interfaces = interfaces
            .iter()
            .map(|(name, carrier)| Interface {
                carrier: *carrier,
                ..interface(name, Some(Medium::UsbNcm), Ipv4Addr::new(169, 254, 5, 1))
            })
            .collect();
        disc.update_inventory(
            host,
            Inventory {
                interfaces,
                ..Inventory::default()
            },
        )
        .await;
        let events = disc.subscribe_link_events().await.unwrap();
        events
            .into_iter()
            .map(|event| (event.underlay_id, event.kind))
            .collect()
    }

    fn event(name: &str, kind: LinkEventKind) -> (String, LinkEventKind) {
        (name.to_owned(), kind)
    }

    #[tokio::test]
    async fn an_interface_that_leaves_the_inventory_goes_down_once_and_up_when_it_returns() {
        use LinkEventKind::{Down, Up};
        let disc = LinkdUnderlayDiscovery::new();
        let host = HostId([5u8; 32]);
        let both = [("cable0", true), ("cable1", true)];
        let up = [event("cable0", Up), event("cable1", Up)];
        assert_eq!(link_events(&disc, host, &both).await, up);
        let down = [event("cable0", Down), event("cable1", Down)];
        assert_eq!(link_events(&disc, host, &[]).await, down);
        assert_eq!(link_events(&disc, host, &[]).await, []);
        assert_eq!(link_events(&disc, host, &both).await, up);
        let one = [("cable1", true)];
        assert_eq!(
            link_events(&disc, host, &one).await,
            [event("cable0", Down)],
            "the interface that stays has no event"
        );
        let other = [("cable0", true)];
        assert_eq!(
            link_events(&disc, host, &other).await,
            [event("cable1", Down), event("cable0", Up)]
        );
    }

    #[tokio::test]
    async fn an_interface_that_was_not_up_leaves_the_inventory_without_an_event() {
        use LinkEventKind::{Down, Up};
        let disc = LinkdUnderlayDiscovery::new();
        let host = HostId([6u8; 32]);
        assert_eq!(link_events(&disc, host, &[("cable0", false)]).await, []);
        assert_eq!(link_events(&disc, host, &[]).await, []);

        // It lost its carrier before it left, and that was the one `Down`.
        let up = link_events(&disc, host, &[("cable0", true)]).await;
        assert_eq!(up, [event("cable0", Up)]);
        let down = link_events(&disc, host, &[("cable0", false)]).await;
        assert_eq!(down, [event("cable0", Down)]);
        assert_eq!(link_events(&disc, host, &[]).await, []);
    }

    #[tokio::test]
    async fn an_interface_goes_down_only_on_the_host_whose_inventory_it_left() {
        use LinkEventKind::{Down, Up};
        let disc = LinkdUnderlayDiscovery::new();
        let (here, there) = (HostId([7u8; 32]), HostId([8u8; 32]));
        let cable = [("cable0", true)];
        assert_eq!(
            link_events(&disc, here, &cable).await,
            [event("cable0", Up)]
        );
        assert_eq!(link_events(&disc, there, &[]).await, []);
        assert_eq!(link_events(&disc, here, &[]).await, [event("cable0", Down)]);
    }

    #[tokio::test]
    async fn darwin_bridge_inventory_classifies_thunderbolt_and_sub2ms_site() {
        let disc = LinkdUnderlayDiscovery::new();
        let h_mac = HostId([0xa1; 32]);
        let h_peer = HostId([0xb2; 32]);
        disc.ingest_darwin_bridge_inventory(
            h_mac,
            Some(h_peer),
            Inventory {
                interfaces: vec![Interface {
                    name: "bridge0".into(),
                    medium: Some(Medium::Thunderbolt),
                    carrier: true,
                    address: Some((
                        Address {
                            ip: Ipv4Addr::new(169, 254, 12, 1),
                            prefix: 16,
                        },
                        AddressSource::Automatic,
                    )),
                    default_route: false,
                    speed_mbps: None,
                    manager_owned: false,
                }],
                ..Inventory::default()
            },
        )
        .await;

        let underlays = disc.discover_underlays(h_mac).await.unwrap();
        assert_eq!(underlays.len(), 1);
        assert_eq!(underlays[0].medium, Some(UnderlayMedium::Thunderbolt));
        assert_eq!(underlays[0].mtu, 9000);
        assert!(underlays[0].is_link_local_cable());

        let edge = disc.measure_edge_metrics(h_mac, h_peer).await.unwrap();
        assert_eq!(edge.pairwise_link_tier, PairwiseLinkTier::ThunderboltUsb4);
        assert!(edge.p95_rtt_ms < 2.0);

        let topo = disc.infer_topology_domains(h_mac).await.unwrap();
        assert_eq!(topo.inferred_site, "site-direct-sub2ms");
    }

    fn interface(name: &str, medium: Option<Medium>, ip: Ipv4Addr) -> Interface {
        Interface {
            name: name.into(),
            medium,
            carrier: true,
            address: Some((Address { ip, prefix: 16 }, AddressSource::Automatic)),
            default_route: false,
            speed_mbps: None,
            manager_owned: false,
        }
    }

    #[tokio::test]
    async fn every_medium_reaches_the_descriptor_whatever_the_interface_is_called() {
        for (medium, expected) in [
            (Some(Medium::Thunderbolt), Some(UnderlayMedium::Thunderbolt)),
            (Some(Medium::UsbNcm), Some(UnderlayMedium::UsbNcm)),
            (
                Some(Medium::DirectEthernet),
                Some(UnderlayMedium::DirectEthernet),
            ),
            (Some(Medium::Lan), Some(UnderlayMedium::Lan)),
            (Some(Medium::Wifi), Some(UnderlayMedium::Wifi)),
            (None, None),
        ] {
            let disc = LinkdUnderlayDiscovery::new();
            let host = HostId([3u8; 32]);
            // A VM bridge shares the `bridge` prefix with the Thunderbolt bridge.
            let inventory = Inventory {
                interfaces: vec![interface(
                    "bridge100",
                    medium,
                    Ipv4Addr::new(169, 254, 5, 1),
                )],
                ..Inventory::default()
            };
            disc.ingest_darwin_bridge_inventory(host, None, inventory)
                .await;
            let paths = disc.discover_underlays(host).await.unwrap();
            assert_eq!(paths[0].medium, expected, "{medium:?}");
        }
    }

    #[tokio::test]
    async fn a_spread_route_is_a_transit_route_of_every_cable_it_has_a_next_hop_on() {
        use link_core::{NextHop, SpreadRoute};
        let disc = LinkdUnderlayDiscovery::new();
        let host = HostId([5u8; 32]);
        let cable = Some(Medium::DirectEthernet);
        disc.update_inventory(
            host,
            Inventory {
                interfaces: vec![
                    interface("cable0", cable, Ipv4Addr::new(169, 254, 5, 1)),
                    interface("cable1", cable, Ipv4Addr::new(169, 254, 6, 1)),
                    interface("cable2", cable, Ipv4Addr::new(169, 254, 7, 1)),
                ],
                spread: vec![SpreadRoute {
                    destination: Ipv4Addr::new(192, 0, 2, 9),
                    hops: vec![
                        NextHop {
                            via: Ipv4Addr::new(169, 254, 5, 2),
                            interface: "cable0".into(),
                        },
                        NextHop {
                            via: Ipv4Addr::new(169, 254, 6, 2),
                            interface: "cable1".into(),
                        },
                    ],
                }],
                ..Inventory::default()
            },
        )
        .await;
        let paths = disc.discover_underlays(host).await.unwrap();
        let hops = |i: usize| -> Vec<(Ipv4Addr, Ipv4Addr)> {
            paths[i]
                .transit_routes
                .iter()
                .map(|r| (r.destination, r.via))
                .collect()
        };
        let destination = Ipv4Addr::new(192, 0, 2, 9);
        assert_eq!(hops(0), [(destination, Ipv4Addr::new(169, 254, 5, 2))]);
        assert_eq!(hops(1), [(destination, Ipv4Addr::new(169, 254, 6, 2))]);
        assert!(
            hops(2).is_empty(),
            "a cable with no next hop carries nothing"
        );
    }

    /// A neighbour is at the end of the cable, so a route to one of its own addresses, on one cable
    /// or spread over several, leads through no one.
    #[tokio::test]
    async fn a_route_to_the_neighbour_itself_is_no_transit_route() {
        use link_core::{NextHop, SpreadRoute};
        let disc = LinkdUnderlayDiscovery::new();
        let host = HostId([6u8; 32]);
        let cable = Some(Medium::DirectEthernet);
        let near = Ipv4Addr::new(169, 254, 5, 2);
        let also_near = Ipv4Addr::new(169, 254, 6, 2);
        let behind = Ipv4Addr::new(192, 0, 2, 9);
        let route = |destination| RouteEntry {
            destination,
            via: near,
            interface: "cable0".into(),
        };
        let spread = |destination| SpreadRoute {
            destination,
            hops: vec![
                NextHop {
                    via: near,
                    interface: "cable0".into(),
                },
                NextHop {
                    via: also_near,
                    interface: "cable1".into(),
                },
            ],
        };
        for (routes, spread) in [
            (vec![route(near), route(behind)], vec![]),
            // A host that spreads in front of its routes has both, and lists each destination once.
            (
                vec![route(near), route(behind)],
                vec![spread(near), spread(behind)],
            ),
            (
                vec![],
                vec![spread(near), spread(also_near), spread(behind)],
            ),
        ] {
            disc.update_inventory(
                host,
                Inventory {
                    interfaces: vec![interface("cable0", cable, Ipv4Addr::new(169, 254, 5, 1))],
                    routes,
                    spread,
                    ..Inventory::default()
                },
            )
            .await;
            let paths = disc.discover_underlays(host).await.unwrap();
            let transit: Vec<_> = paths[0]
                .transit_routes
                .iter()
                .map(|r| (r.destination, r.via))
                .collect();
            assert_eq!(transit, [(behind, near)]);
        }
    }

    #[tokio::test]
    async fn transit_routes_belong_to_the_interface_they_leave_through() {
        let disc = LinkdUnderlayDiscovery::new();
        let host = HostId([4u8; 32]);
        let route = |last: u8, interface: &str| RouteEntry {
            destination: Ipv4Addr::new(192, 0, 2, last),
            via: Ipv4Addr::new(169, 254, 5, last),
            interface: interface.into(),
        };
        let cable = Some(Medium::DirectEthernet);
        disc.update_inventory(
            host,
            Inventory {
                interfaces: vec![
                    interface("cable0", cable, Ipv4Addr::new(169, 254, 5, 1)),
                    interface("cable1", cable, Ipv4Addr::new(169, 254, 6, 1)),
                ],
                routes: vec![route(7, "cable0"), route(8, "cable1"), route(9, "cable0")],
                ..Inventory::default()
            },
        )
        .await;
        let paths = disc.discover_underlays(host).await.unwrap();
        let destinations = |i: usize| -> Vec<u8> {
            paths[i]
                .transit_routes
                .iter()
                .map(|r| r.destination.octets()[3])
                .collect()
        };
        assert_eq!(destinations(0), [7, 9]);
        assert_eq!(destinations(1), [8]);
        assert_eq!(
            paths[1].transit_routes[0].via,
            Ipv4Addr::new(169, 254, 5, 8)
        );
    }
}
