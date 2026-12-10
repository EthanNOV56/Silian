//! Persona-neutral world map topology (`world_map.toml`), open-hours checks,
//! and deterministic shortest-path routing for transit activities.

use serde::{Deserialize, Serialize};
use silian_protocol::Error;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

fn default_true() -> bool {
    true
}

fn default_medium_friction() -> ReplyFriction {
    ReplyFriction::Medium
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyFriction {
    #[default]
    Low,
    Medium,
    High,
}

impl ReplyFriction {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalAnchorSpec {
    #[serde(default)]
    pub anchor_label: String,
    #[serde(default)]
    pub latitude: Option<f64>,
    #[serde(default)]
    pub longitude: Option<f64>,
    #[serde(default)]
    pub holiday_calendar: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocationNode {
    pub id: String,
    pub name: String,
    pub zone: String,
    #[serde(default = "default_true")]
    pub indoor: bool,
    #[serde(default)]
    pub reply_friction: ReplyFriction,
    #[serde(default)]
    pub open_hour: Option<u8>,
    #[serde(default)]
    pub close_hour: Option<u8>,
    #[serde(default)]
    pub affordances: Vec<String>,
    #[serde(default)]
    pub ambient_tags: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocationEdge {
    pub from: String,
    pub to: String,
    pub mode: String,
    pub travel_ms: i64,
    #[serde(default = "default_true")]
    pub bidirectional: bool,
    #[serde(default = "default_medium_friction")]
    pub transit_friction: ReplyFriction,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorldMapPack {
    pub schema_version: u32,
    pub world_id: String,
    pub world_rev: u64,
    pub display_name: String,
    pub timezone: String,
    pub tz_offset_ms: i64,
    #[serde(default)]
    pub external_anchor: ExternalAnchorSpec,
    pub locations: Vec<LocationNode>,
    #[serde(default)]
    pub edges: Vec<LocationEdge>,
}

fn valid_world_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'))
}

fn valid_location_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | ':'))
}

pub fn validate_world_map(pack: &WorldMapPack) -> Result<(), Error> {
    if pack.schema_version != 1 {
        return Err(Error::Invalid);
    }
    if !valid_world_id(&pack.world_id) || pack.world_rev == 0 {
        return Err(Error::Invalid);
    }
    let dn_chars = pack.display_name.trim().chars().count();
    if dn_chars == 0 || dn_chars > 64 || pack.display_name.chars().any(|c| c.is_control()) {
        return Err(Error::Invalid);
    }
    if pack.timezone.trim().is_empty() || pack.timezone.len() > 64 {
        return Err(Error::Invalid);
    }
    const MIN_TZ_MS: i64 = -12 * 3_600_000;
    const MAX_TZ_MS: i64 = 14 * 3_600_000;
    if !(MIN_TZ_MS..=MAX_TZ_MS).contains(&pack.tz_offset_ms) {
        return Err(Error::Invalid);
    }
    match (
        pack.external_anchor.latitude,
        pack.external_anchor.longitude,
    ) {
        (Some(lat), Some(lon)) => {
            if !lat.is_finite()
                || !lon.is_finite()
                || !(-90.0..=90.0).contains(&lat)
                || !(-180.0..=180.0).contains(&lon)
            {
                return Err(Error::Invalid);
            }
        }
        (None, None) => {}
        _ => return Err(Error::Invalid),
    }
    if pack.external_anchor.anchor_label.chars().count() > 48
        || pack
            .external_anchor
            .anchor_label
            .chars()
            .any(|c| c.is_control())
    {
        return Err(Error::Invalid);
    }
    if pack.locations.is_empty() || pack.locations.len() > 64 || pack.edges.len() > 256 {
        return Err(Error::Invalid);
    }
    let mut ids = BTreeSet::new();
    for loc in &pack.locations {
        if !valid_location_id(&loc.id) || !ids.insert(loc.id.as_str()) {
            return Err(Error::Invalid);
        }
        let n_chars = loc.name.trim().chars().count();
        if n_chars == 0 || n_chars > 48 || loc.name.chars().any(|c| c.is_control()) {
            return Err(Error::Invalid);
        }
        if loc.zone.trim().is_empty() || loc.zone.len() > 32 {
            return Err(Error::Invalid);
        }
        if loc.open_hour.is_some_and(|h| h > 23) || loc.close_hour.is_some_and(|h| h > 23) {
            return Err(Error::Invalid);
        }
        if loc.open_hour.is_some() != loc.close_hour.is_some() {
            return Err(Error::Invalid);
        }
        if loc.affordances.len() > 24 || loc.ambient_tags.len() > 8 {
            return Err(Error::Invalid);
        }
        for a in &loc.affordances {
            if a.trim().is_empty() || a.len() > 32 {
                return Err(Error::Invalid);
            }
        }
    }
    for edge in &pack.edges {
        if edge.from == edge.to
            || !ids.contains(edge.from.as_str())
            || !ids.contains(edge.to.as_str())
        {
            return Err(Error::Invalid);
        }
        if edge.mode.trim().is_empty() || edge.mode.len() > 24 {
            return Err(Error::Invalid);
        }
        if !(60_000..=7_200_000).contains(&edge.travel_ms) {
            return Err(Error::Invalid);
        }
    }
    Ok(())
}

pub fn parse_world_map_toml(raw: &str) -> Result<WorldMapPack, String> {
    let pack: WorldMapPack =
        toml::from_str(raw).map_err(|e| format!("invalid world_map TOML: {e}"))?;
    validate_world_map(&pack).map_err(|_| {
        format!(
            "world_map validation failed for world_id='{}'",
            pack.world_id
        )
    })?;
    Ok(pack)
}

pub fn find_location<'a>(pack: &'a WorldMapPack, id: &str) -> Option<&'a LocationNode> {
    pack.locations.iter().find(|l| l.id == id)
}

pub fn is_location_open(node: &LocationNode, local_hour: u8) -> bool {
    match (node.open_hour, node.close_hour) {
        (Some(open), Some(close)) => {
            if open == close {
                true
            } else if open < close {
                local_hour >= open && local_hour < close
            } else {
                local_hour >= open || local_hour < close
            }
        }
        _ => true,
    }
}

/// Deterministic Dijkstra shortest path over the world topology graph.
/// Returns `(path_location_ids, total_travel_ms, max_transit_friction)`.
pub fn shortest_path(
    pack: &WorldMapPack,
    from: &str,
    to: &str,
) -> Option<(Vec<String>, i64, ReplyFriction)> {
    find_location(pack, from)?;
    find_location(pack, to)?;
    if from == to {
        return Some((vec![from.to_owned()], 0, ReplyFriction::Low));
    }

    let mut adj: BTreeMap<&str, Vec<(&str, i64, ReplyFriction)>> = BTreeMap::new();
    for edge in &pack.edges {
        adj.entry(edge.from.as_str()).or_default().push((
            edge.to.as_str(),
            edge.travel_ms,
            edge.transit_friction,
        ));
        if edge.bidirectional {
            adj.entry(edge.to.as_str()).or_default().push((
                edge.from.as_str(),
                edge.travel_ms,
                edge.transit_friction,
            ));
        }
    }

    #[derive(Clone, Eq, PartialEq)]
    struct QueueItem<'a> {
        cost: i64,
        node: &'a str,
    }
    impl Ord for QueueItem<'_> {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            other
                .cost
                .cmp(&self.cost)
                .then_with(|| other.node.cmp(self.node))
        }
    }
    impl PartialOrd for QueueItem<'_> {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }

    let mut dist: BTreeMap<&str, i64> = BTreeMap::new();
    let mut prev: BTreeMap<&str, (&str, ReplyFriction)> = BTreeMap::new();
    let mut heap = BinaryHeap::new();
    dist.insert(from, 0);
    heap.push(QueueItem {
        cost: 0,
        node: from,
    });

    while let Some(QueueItem { cost, node }) = heap.pop() {
        if node == to {
            break;
        }
        if dist.get(node).copied().unwrap_or(i64::MAX) < cost {
            continue;
        }
        if let Some(neighbors) = adj.get(node) {
            for &(next, w, fric) in neighbors {
                let next_cost = cost.saturating_add(w);
                if next_cost < dist.get(next).copied().unwrap_or(i64::MAX) {
                    dist.insert(next, next_cost);
                    prev.insert(next, (node, fric));
                    heap.push(QueueItem {
                        cost: next_cost,
                        node: next,
                    });
                }
            }
        }
    }

    let total = *dist.get(to)?;
    let mut path = vec![to.to_owned()];
    let mut max_friction = ReplyFriction::Low;
    let mut cur = to;
    while cur != from {
        let &(p, f) = prev.get(cur)?;
        if f > max_friction {
            max_friction = f;
        }
        path.push(p.to_owned());
        cur = p;
    }
    path.reverse();
    Some((path, total, max_friction))
}
