//! Pure multi-hop routing over the graph of direct links, for any topology.
//!
//! Each machine advertises its direct links; [`routes`] turns the combined graph into the next hop
//! for every machine that is not directly cabled, and names the machines that must forward traffic.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

/// A direct link between two machines, identified by machine id.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DirectLink {
    /// Identifies this cable or segment among parallel links, for example the interface pair.
    pub name: String,
    pub a: String,
    pub b: String,
    /// Usable only while the link is up and probed healthy.
    pub up: bool,
    /// Relative cost of crossing the link; lower is preferred (for example inverse speed).
    pub cost: u32,
}

/// How `from` reaches `to`: the neighbour to send to first, and the full path including both ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub from: String,
    pub to: String,
    pub next_hop: String,
    pub path: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Routing {
    /// One entry per ordered pair of machines that are connected only through others.
    pub routes: Vec<Route>,
    /// Machines that sit in the middle of at least one route and so need IP forwarding on.
    pub forwarders: BTreeSet<String>,
}

/// A shared layer-2 segment whose members all reach each other directly, for example two Macs
/// cabled to a third that bridges its Thunderbolt ports. Machines that only relay frames at layer 2
/// (and may not run linkd) are not members: only the machines that take part are listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub name: String,
    pub members: Vec<String>,
    pub up: bool,
    pub cost: u32,
}

/// Expands each segment into one direct link per member pair, so routing treats members of a
/// bridged segment as adjacent and never needs a layer-3 relay between them.
pub fn expand_segments(segments: &[Segment]) -> Vec<DirectLink> {
    let mut links = Vec::new();
    for segment in segments {
        let mut members = segment.members.clone();
        members.sort();
        members.dedup();
        for (i, a) in members.iter().enumerate() {
            for b in &members[i + 1..] {
                links.push(DirectLink {
                    name: format!("{}:{a}:{b}", segment.name),
                    a: a.clone(),
                    b: b.clone(),
                    up: segment.up,
                    cost: segment.cost,
                });
            }
        }
    }
    links
}

/// Parallel links between one pair of machines that should carry traffic together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bundle {
    pub a: String,
    pub b: String,
    /// Names of the up links with the lowest cost for the pair, sorted; spread flows over these.
    pub members: Vec<String>,
}

/// Groups up links by machine pair and keeps, for each pair with more than one link at its lowest
/// cost, those equal-cost members. A pair with a single best link has no bundle, and slower
/// parallel links stay out so they carry traffic only when the faster ones are down.
pub fn bundles(links: &[DirectLink]) -> Vec<Bundle> {
    let mut by_pair: BTreeMap<(&str, &str), Vec<&DirectLink>> = BTreeMap::new();
    for link in links.iter().filter(|l| l.up) {
        let pair = if link.a <= link.b {
            (link.a.as_str(), link.b.as_str())
        } else {
            (link.b.as_str(), link.a.as_str())
        };
        by_pair.entry(pair).or_default().push(link);
    }
    by_pair
        .into_iter()
        .filter_map(|((a, b), group)| {
            let best = group.iter().map(|l| l.cost).min()?;
            let mut members: Vec<String> = group
                .iter()
                .filter(|l| l.cost == best)
                .map(|l| l.name.clone())
                .collect();
            members.sort();
            (members.len() > 1).then(|| Bundle {
                a: a.into(),
                b: b.into(),
                members,
            })
        })
        .collect()
}

/// Computes least-cost routes for every ordered pair that has no direct up link.
///
/// A direct up link is always used for its own pair, even when a relayed path is cheaper, so
/// adjacent machines never depend on a third. Ties between equal-cost paths break the same way on
/// every machine for the same graph, so all machines agree on the routes. Pairs with no path are
/// omitted.
pub fn routes(links: &[DirectLink]) -> Routing {
    let mut adjacency: BTreeMap<&str, BTreeMap<&str, u32>> = BTreeMap::new();
    for link in links {
        adjacency.entry(&link.a).or_default();
        adjacency.entry(&link.b).or_default();
        if link.up {
            for (x, y) in [(&link.a, &link.b), (&link.b, &link.a)] {
                let cost = adjacency
                    .entry(x)
                    .or_default()
                    .entry(y)
                    .or_insert(link.cost);
                *cost = (*cost).min(link.cost);
            }
        }
    }
    let mut result = Routing::default();
    for &from in adjacency.keys() {
        let mut best: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        let mut heap = BinaryHeap::from([Reverse((0u32, vec![from]))]);
        while let Some(Reverse((cost, path))) = heap.pop() {
            let node = path[path.len() - 1];
            if best.contains_key(node) {
                continue;
            }
            best.insert(node, path.clone());
            for (&next, &step) in &adjacency[node] {
                if !best.contains_key(next) {
                    let mut extended = path.clone();
                    extended.push(next);
                    heap.push(Reverse((cost + step, extended)));
                }
            }
        }
        for &to in adjacency.keys() {
            if to == from || adjacency[from].contains_key(to) {
                continue;
            }
            let Some(path) = best.get(to) else { continue };
            result
                .forwarders
                .extend(path[1..path.len() - 1].iter().map(|s| s.to_string()));
            result.routes.push(Route {
                from: from.into(),
                to: to.into(),
                next_hop: path[1].into(),
                path: path.iter().map(|s| s.to_string()).collect(),
            });
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring(up: [bool; 4]) -> Vec<DirectLink> {
        [("A", "B"), ("B", "C"), ("C", "D"), ("D", "A")]
            .iter()
            .zip(up)
            .map(|((a, b), up)| DirectLink {
                name: format!("{a}{b}"),
                a: (*a).into(),
                b: (*b).into(),
                up,
                cost: 1,
            })
            .collect()
    }

    fn find<'a>(r: &'a Routing, from: &str, to: &str) -> Option<&'a Route> {
        r.routes.iter().find(|x| x.from == from && x.to == to)
    }

    #[test]
    fn ring_routes_b_to_d_in_two_hops_with_a_tie_broken_deterministically() {
        let r = routes(&ring([true; 4]));
        let route = find(&r, "B", "D").expect("B reaches D");
        assert_eq!(route.path, ["B", "A", "D"]);
        assert_eq!(route.next_hop, "A");
        assert_eq!(find(&r, "D", "B").unwrap().path, ["D", "A", "B"]);
        assert!(find(&r, "A", "B").is_none(), "adjacent pairs need no route");
    }

    #[test]
    fn tie_break_makes_the_smaller_ids_the_relays() {
        let r = routes(&ring([true; 4]));
        assert_eq!(
            r.forwarders,
            BTreeSet::from(["A".to_string(), "B".to_string()])
        );
    }

    #[test]
    fn route_moves_to_the_other_side_when_a_link_drops() {
        let r = routes(&ring([false, true, true, true]));
        let route = find(&r, "B", "D").unwrap();
        assert_eq!(route.path, ["B", "C", "D"]);
        assert_eq!(find(&r, "A", "B").unwrap().path, ["A", "D", "C", "B"]);
    }

    #[test]
    fn partitioned_machines_have_no_route() {
        let r = routes(&ring([false, true, false, true]));
        assert!(find(&r, "A", "C").is_none());
        assert!(find(&r, "B", "D").is_none());
        assert!(
            r.routes.is_empty(),
            "the two pairs are each directly cabled"
        );
    }

    fn graph(edges: &[(&str, &str, u32)]) -> Vec<DirectLink> {
        edges
            .iter()
            .map(|&(a, b, cost)| DirectLink {
                name: format!("{a}{b}"),
                a: a.into(),
                b: b.into(),
                up: true,
                cost,
            })
            .collect()
    }

    #[test]
    fn line_relays_through_every_interior_machine() {
        let r = routes(&graph(&[("A", "B", 1), ("B", "C", 1), ("C", "D", 1)]));
        assert_eq!(find(&r, "A", "D").unwrap().path, ["A", "B", "C", "D"]);
        assert_eq!(
            r.forwarders,
            BTreeSet::from(["B".to_string(), "C".to_string()])
        );
    }

    #[test]
    fn star_relays_only_through_the_hub() {
        let r = routes(&graph(&[("H", "A", 1), ("H", "B", 1), ("H", "C", 1)]));
        assert_eq!(find(&r, "A", "C").unwrap().path, ["A", "H", "C"]);
        assert_eq!(r.forwarders, BTreeSet::from(["H".to_string()]));
    }

    #[test]
    fn full_mesh_needs_no_routes_and_no_forwarding() {
        let edges = [
            ("A", "B", 1),
            ("A", "C", 1),
            ("A", "D", 1),
            ("B", "C", 1),
            ("B", "D", 1),
            ("C", "D", 1),
        ];
        assert_eq!(routes(&graph(&edges)), Routing::default());
    }

    #[test]
    fn tree_routes_across_the_branches() {
        let r = routes(&graph(&[
            ("R", "X", 1),
            ("R", "Y", 1),
            ("X", "P", 1),
            ("Y", "Q", 1),
        ]));
        assert_eq!(find(&r, "P", "Q").unwrap().path, ["P", "X", "R", "Y", "Q"]);
    }

    #[test]
    fn cheaper_relayed_path_beats_a_shorter_slow_one() {
        let r = routes(&graph(&[
            ("A", "B", 1),
            ("B", "C", 1),
            ("A", "D", 100),
            ("D", "C", 100),
        ]));
        assert_eq!(find(&r, "A", "C").unwrap().path, ["A", "B", "C"]);
        let slow_hops = routes(&graph(&[("A", "C", 100), ("A", "B", 1), ("B", "C", 1)]));
        assert!(
            find(&slow_hops, "A", "C").is_none(),
            "a direct link is always used for its own pair"
        );
    }

    #[test]
    fn every_machine_computes_the_same_routes_whatever_the_link_order() {
        let mut edges = graph(&[("A", "B", 1), ("B", "C", 1), ("C", "D", 1), ("D", "A", 1)]);
        let forward = routes(&edges);
        edges.reverse();
        let mut a = forward.routes;
        let mut b = routes(&edges).routes;
        a.sort_by(|x, y| (&x.from, &x.to).cmp(&(&y.from, &y.to)));
        b.sort_by(|x, y| (&x.from, &x.to).cmp(&(&y.from, &y.to)));
        assert_eq!(a, b);
    }

    fn named(name: &str, a: &str, b: &str, cost: u32, up: bool) -> DirectLink {
        DirectLink {
            name: name.into(),
            a: a.into(),
            b: b.into(),
            up,
            cost,
        }
    }

    #[test]
    fn two_equal_cables_between_a_pair_form_a_bundle_either_way_round() {
        let b = bundles(&[
            named("tb1", "A", "B", 1, true),
            named("tb2", "B", "A", 1, true),
        ]);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].members, ["tb1", "tb2"]);
    }

    #[test]
    fn slower_parallel_link_stays_out_until_the_faster_ones_drop() {
        let links = [
            named("tb", "A", "B", 1, true),
            named("lan", "A", "B", 50, true),
        ];
        assert!(bundles(&links).is_empty());
        let one_down = [
            named("tb1", "A", "B", 1, false),
            named("tb2", "A", "B", 1, true),
            named("lan", "A", "B", 50, true),
        ];
        assert!(bundles(&one_down).is_empty());
    }

    #[test]
    fn lan_carries_the_pair_when_the_cable_is_down() {
        let r = routes(&[
            named("tb", "A", "B", 1, false),
            named("lan-ab", "A", "B", 50, true),
            named("lan-bc", "B", "C", 50, true),
        ]);
        assert_eq!(find(&r, "A", "C").unwrap().path, ["A", "B", "C"]);
    }

    #[test]
    fn a_bridging_relay_without_linkd_makes_its_neighbours_adjacent() {
        let segment = Segment {
            name: "bridge".into(),
            members: vec!["C".into(), "A".into()],
            up: true,
            cost: 2,
        };
        let links = expand_segments(&[segment]);
        assert_eq!(links.len(), 1);
        assert_eq!((links[0].a.as_str(), links[0].b.as_str()), ("A", "C"));
        assert_eq!(routes(&links), Routing::default());
    }

    #[test]
    fn a_segment_joins_a_routed_chain() {
        let mut links = expand_segments(&[Segment {
            name: "bridge".into(),
            members: vec!["A".into(), "B".into(), "C".into()],
            up: true,
            cost: 1,
        }]);
        links.push(named("tb", "C", "D", 1, true));
        let r = routes(&links);
        assert_eq!(find(&r, "A", "D").unwrap().path, ["A", "C", "D"]);
        assert_eq!(r.forwarders, BTreeSet::from(["C".to_string()]));
    }
}
