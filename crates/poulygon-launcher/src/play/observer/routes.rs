//! Observed directed passages survive reconnects; upcoming steps still use live collision checks.
use super::navigation;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

const MAX_EDGES: usize = 512;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Routes {
    dimension: Option<i32>,
    edges: Vec<Edge>,
    dimensions: std::collections::BTreeMap<i32, Vec<Edge>>,
    #[serde(skip)]
    edge_index: HashMap<([i32; 3], [i32; 3]), usize>,
    #[serde(skip)]
    blocked_set: HashSet<([i32; 3], [i32; 3])>,
    #[serde(skip)]
    indexed: bool,
    #[serde(skip)]
    previous: Option<[f32; 3]>,
    #[serde(skip)]
    recent: VecDeque<([i32; 3], [i32; 3])>,
    #[serde(skip)]
    goal: Option<[i32; 3]>,
    #[serde(skip)]
    best: Option<f32>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Edge {
    from: [f32; 3],
    to: [f32; 3],
    blocked: bool,
    verified: u64,
}

fn key(p: [f32; 3]) -> [i32; 3] {
    [
        p[0].floor() as i32,
        (p[1] * 16.).round() as i32,
        p[2].floor() as i32,
    ]
}

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2]) + (a[1] - b[1]).abs()
}

fn trim_edges(edges: &mut Vec<Edge>) {
    if edges.len() <= MAX_EDGES {
        return;
    }
    // Keep the freshest edges (prioritizing blocked edges that prevent oscillation).
    edges.sort_unstable_by(|a, b| {
        b.blocked
            .cmp(&a.blocked)
            .then_with(|| b.verified.cmp(&a.verified))
    });
    edges.truncate(MAX_EDGES);
}

impl Routes {
    fn rebuild_indices(&mut self) {
        trim_edges(&mut self.edges);
        self.edge_index.clear();
        self.blocked_set.clear();
        for (i, e) in self.edges.iter().enumerate() {
            let pair = (key(e.from), key(e.to));
            self.edge_index.insert(pair, i);
            if e.blocked {
                self.blocked_set.insert(pair);
            }
        }
        self.indexed = true;
    }

    /// Trims deserialized history to bounded capacity and builds O(1) lookup indices.
    pub fn prune(&mut self) {
        for edges in self.dimensions.values_mut() {
            trim_edges(edges);
        }
        self.rebuild_indices();
    }

    pub fn observe(
        &mut self,
        world: &sim::PaletteWorld<'_>,
        dimension: i32,
        feet: [f32; 3],
        goal: Option<[f32; 3]>,
    ) {
        if !self.indexed {
            self.rebuild_indices();
        }
        if self.dimension != Some(dimension) {
            self.previous = None;
            // Different dimensions are never joined by a walking edge.
            if let Some(old) = self.dimension {
                let mut old_edges = std::mem::take(&mut self.edges);
                trim_edges(&mut old_edges);
                self.dimensions.insert(old, old_edges);
            }
            self.dimension = Some(dimension);
            self.edges = self.dimensions.remove(&dimension).unwrap_or_default();
            self.rebuild_indices();
        }
        if self.goal != goal.map(key) {
            self.goal = goal.map(key);
            self.recent.clear();
            self.best = None;
        }
        if let Some(goal) = goal {
            let d = distance(feet, goal);
            if self.best.is_none_or(|old| d + 1. < old) {
                self.best = Some(d);
                self.recent.clear();
            }
        }
        let Some(previous) = self.previous else {
            self.previous = Some(feet);
            return;
        };
        if key(previous) == key(feet) {
            return;
        }
        self.previous = Some(feet);
        if distance(previous, feet) > 2.5 {
            self.recent.clear();
            return;
        }
        let pair = (key(previous), key(feet));
        self.recent.push_back(pair);
        if self.recent.len() > 32 {
            self.recent.pop_front();
        }
        let oscillating = goal.is_some() && self.recent.iter().filter(|p| **p == pair).count() >= 3;
        let now_stamp = super::super::progress::stamp();
        for (from, to) in [(previous, feet), (feet, previous)] {
            if navigation::passage(world, from, to).is_none() {
                continue;
            }
            let edge_key = (key(from), key(to));
            let blocked = oscillating && edge_key.0 == pair.0;
            if let Some(&idx) = self.edge_index.get(&edge_key) {
                if let Some(edge) = self.edges.get_mut(idx) {
                    edge.verified = now_stamp;
                    edge.blocked |= blocked;
                    if edge.blocked {
                        self.blocked_set.insert(edge_key);
                    }
                }
            } else {
                let idx = self.edges.len();
                self.edges.push(Edge {
                    from,
                    to,
                    blocked,
                    verified: now_stamp,
                });
                self.edge_index.insert(edge_key, idx);
                if blocked {
                    self.blocked_set.insert(edge_key);
                }
            }
        }
        if self.edges.len() > MAX_EDGES + 64 {
            self.rebuild_indices();
        }
    }

    pub fn forbidden(&self, from: [f32; 3], to: [f32; 3]) -> bool {
        if self.indexed {
            self.blocked_set.contains(&(key(from), key(to)))
        } else {
            self.edges
                .iter()
                .any(|e| e.blocked && key(e.from) == key(from) && key(e.to) == key(to))
        }
    }

    pub fn terrain_changed(&mut self, p: [i32; 3]) {
        let mut changed = false;
        for e in &mut self.edges {
            if e.blocked
                && [e.from, e.to].iter().any(|v| {
                    (v[0] - p[0] as f32).abs() < 2.
                        && (v[2] - p[2] as f32).abs() < 2.
                        && (v[1] - p[1] as f32).abs() < 3.
                })
            {
                e.blocked = false;
                self.blocked_set.remove(&(key(e.from), key(e.to)));
                changed = true;
            }
        }
        if changed && !self.indexed {
            self.rebuild_indices();
        }
    }

    /// Choose a checked waypoint on a previously travelled route, without inventing reverse edges.
    pub fn waypoint(
        &self,
        world: &sim::PaletteWorld<'_>,
        feet: [f32; 3],
        goal: [f32; 3],
    ) -> Option<[f32; 3]> {
        if distance(feet, goal) < 8. || self.edges.is_empty() {
            return None;
        }
        let mut outgoing: HashMap<[i32; 3], Vec<&Edge>> = HashMap::new();
        for e in self.edges.iter().filter(|e| !e.blocked) {
            outgoing.entry(key(e.from)).or_default().push(e);
        }
        let start = key(feet);
        let mut queue = VecDeque::from([(start, feet)]);
        let mut seen = HashSet::from([start]);
        let mut expanded = 0_usize;
        // Best partial chain seen, for the fallback below.
        let mut best: Option<([f32; 3], f32)> = None;
        while let Some((cell, first)) = queue.pop_front() {
            expanded += 1;
            if expanded > 128 {
                break;
            }
            for e in outgoing.get(&cell).into_iter().flatten() {
                if !seen.insert(key(e.to)) {
                    continue;
                }
                let first = if cell == start { e.to } else { first };
                if distance(e.to, goal) < 2. && navigation::passage(world, feet, first).is_some() {
                    return Some(first);
                }
                let d = distance(e.to, goal);
                if best.is_none_or(|(_, bd)| d < bd) {
                    best = Some((first, d));
                }
                queue.push_back((key(e.to), first));
            }
        }
        // No remembered route reaches the goal, but a partial
        // chain can still be the only way out of a walled area:
        // the life that escaped the spawn crater walked east
        // through the ring opening before turning for the
        // shelter, and requiring a complete chain to the shelter
        // discarded that exit. Follow the best partial chain
        // when it closes real distance on the goal; the free
        // search takes over where memory ends.
        if let Some((first, d)) = best {
            if d + 2. < distance(feet, goal)
                && navigation::passage(world, feet, first).is_some()
            {
                return Some(first);
            }
        }
        None
    }
}
