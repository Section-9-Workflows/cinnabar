//! Observed directed passages survive reconnects; upcoming steps still use live collision checks.
use super::navigation;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Routes {
    dimension: Option<i32>,
    edges: Vec<Edge>,
    dimensions: std::collections::BTreeMap<i32, Vec<Edge>>,
    #[serde(skip)]
    previous: Option<[f32; 3]>,
    #[serde(skip)]
    recent: VecDeque<([i32; 3], [i32; 3])>,
    #[serde(skip)]
    goal: Option<[i32; 3]>,
    #[serde(skip)]
    best: Option<f32>,
}
#[derive(Serialize, Deserialize)]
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
impl Routes {
    pub fn observe(
        &mut self,
        world: &sim::PaletteWorld<'_>,
        dimension: i32,
        feet: [f32; 3],
        goal: Option<[f32; 3]>,
    ) {
        if self.dimension != Some(dimension) {
            self.previous = None;
            // Different dimensions are never joined by a walking edge.
            if let Some(old) = self.dimension {
                self.dimensions.insert(old, std::mem::take(&mut self.edges));
            }
            self.dimension = Some(dimension);
            self.edges = self.dimensions.remove(&dimension).unwrap_or_default();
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
        for (from, to) in [(previous, feet), (feet, previous)] {
            if navigation::passage(world, from, to).is_none() {
                continue;
            }
            let blocked = oscillating && key(from) == pair.0;
            if let Some(edge) = self
                .edges
                .iter_mut()
                .find(|e| key(e.from) == key(from) && key(e.to) == key(to))
            {
                edge.verified = super::super::progress::stamp();
                edge.blocked |= blocked;
            } else {
                self.edges.push(Edge {
                    from,
                    to,
                    blocked,
                    verified: super::super::progress::stamp(),
                });
            }
        }
    }
    pub fn forbidden(&self, from: [f32; 3], to: [f32; 3]) -> bool {
        self.edges
            .iter()
            .any(|e| e.blocked && key(e.from) == key(from) && key(e.to) == key(to))
    }
    pub fn terrain_changed(&mut self, p: [i32; 3]) {
        for e in &mut self.edges {
            if [e.from, e.to].iter().any(|v| {
                (v[0] - p[0] as f32).abs() < 2.
                    && (v[2] - p[2] as f32).abs() < 2.
                    && (v[1] - p[1] as f32).abs() < 3.
            }) {
                e.blocked = false;
            }
        }
    }
    /// Choose a checked waypoint on a previously travelled route, without inventing reverse edges.
    pub fn waypoint(
        &self,
        world: &sim::PaletteWorld<'_>,
        feet: [f32; 3],
        goal: [f32; 3],
    ) -> Option<[f32; 3]> {
        if distance(feet, goal) < 8. {
            return None;
        }
        let mut outgoing: HashMap<[i32; 3], Vec<&Edge>> = HashMap::new();
        for e in self.edges.iter().filter(|e| !e.blocked) {
            outgoing.entry(key(e.from)).or_default().push(e);
        }
        let mut queue = VecDeque::from([(key(feet), feet)]);
        let mut seen = std::collections::HashSet::from([key(feet)]);
        while let Some((cell, first)) = queue.pop_front() {
            for e in outgoing.get(&cell).into_iter().flatten() {
                if !seen.insert(key(e.to)) {
                    continue;
                }
                let first = if cell == key(feet) { e.to } else { first };
                if distance(e.to, goal) < 2. && navigation::passage(world, feet, first).is_some() {
                    return Some(first);
                }
                queue.push_back((key(e.to), first));
            }
        }
        None
    }
}
