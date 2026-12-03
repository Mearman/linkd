//! Pure multi-hop routing over the graph of direct links.
//!
//! Each machine advertises its direct links; [`routes`] turns the combined graph into the next hop
//! for every non-adjacent machine, and names the machines that must forward traffic.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// A direct link between two machines, identified by machine id.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DirectLink {
    pub a: String,
    pub b: String,
    /// Usable only while the link is up and probed healthy.
    pub up: bool,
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

/// Computes shortest-path routes for every ordered pair that has no direct up link.
///
/// Ties break on the lexicographically smallest path, so every machine computes the same answer
/// from the same graph. Pairs with no path are omitted.
pub fn routes(links: &[DirectLink]) -> Routing {
    let mut adjacency: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for link in links {
        adjacency.entry(&link.a).or_default();
        adjacency.entry(&link.b).or_default();
        if link.up {
            adjacency.entry(&link.a).or_default().insert(&link.b);
            adjacency.entry(&link.b).or_default().insert(&link.a);
        }
    }
    let mut result = Routing::default();
    for &from in adjacency.keys() {
        let mut parent: BTreeMap<&str, &str> = BTreeMap::new();
        let mut seen: BTreeSet<&str> = BTreeSet::from([from]);
        let mut queue = VecDeque::from([from]);
        while let Some(node) = queue.pop_front() {
            for &next in &adjacency[node] {
                if seen.insert(next) {
                    parent.insert(next, node);
                    queue.push_back(next);
                }
            }
        }
        for &to in adjacency.keys() {
            if to == from || adjacency[from].contains(to) || !parent.contains_key(to) {
                continue;
            }
            let mut path = vec![to];
            while let Some(&p) = parent.get(path[path.len() - 1]) {
                path.push(p);
            }
            path.reverse();
            result
                .forwarders
                .extend(path[1..path.len() - 1].iter().map(|s| s.to_string()));
            result.routes.push(Route {
                from: from.into(),
                to: to.into(),
                next_hop: path[1].into(),
                path: path.into_iter().map(String::from).collect(),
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
                a: (*a).into(),
                b: (*b).into(),
                up,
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
}
