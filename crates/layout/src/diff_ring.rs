use ipc_proto::messages::DiffError;
use ipc_proto::types::{AgentNodeId, DomEpoch, Rect, SemanticDiff, SemanticNode, SemanticSnapshot};
use std::collections::{HashMap, VecDeque};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitReport {
    pub epoch: DomEpoch,
    pub changed: bool,
    pub interactive_nodes_changed: bool,
}

pub struct SemanticHistory {
    capacity: usize,
    ring: VecDeque<SemanticSnapshot>,
}

impl SemanticHistory {
    pub fn new(capacity: usize) -> Self {
        assert!(
            capacity >= 2,
            "SemanticHistory requires capacity of at least 2"
        );
        Self {
            capacity,
            ring: VecDeque::with_capacity(capacity),
        }
    }

    pub fn latest(&self) -> Option<&SemanticSnapshot> {
        self.ring.back()
    }

    pub fn commit(&mut self, snapshot: SemanticSnapshot) -> CommitReport {
        let (changed, interactive_changed) = match self.ring.back() {
            None => (true, snapshot.nodes.iter().any(|n| n.interactive)),
            Some(prev) => {
                let diff = compute_diff(prev, &snapshot);
                let any_change =
                    !diff.added.is_empty() || !diff.updated.is_empty() || !diff.removed.is_empty();

                let interactive_hit = diff.added.iter().any(|n| n.interactive)
                    || diff.updated.iter().any(|n| n.interactive)
                    || prev
                        .nodes
                        .iter()
                        .any(|n| n.interactive && diff.removed.contains(&n.id));

                (any_change, interactive_hit)
            }
        };

        let epoch = snapshot.epoch;
        if self.ring.len() == self.capacity {
            self.ring.pop_front();
        }
        self.ring.push_back(snapshot);

        CommitReport {
            epoch,
            changed,
            interactive_nodes_changed: interactive_changed,
        }
    }

    pub fn diff_since(&self, since_epoch: DomEpoch) -> Result<SemanticDiff, DiffError> {
        let Some(latest) = self.ring.back() else {
            return Err(DiffError::EpochExpired {
                oldest_available: DomEpoch(0),
            });
        };

        if since_epoch == latest.epoch {
            return Ok(SemanticDiff {
                base_epoch: since_epoch,
                new_epoch: latest.epoch,
                added: Vec::new(),
                updated: Vec::new(),
                removed: Vec::new(),
            });
        }

        let Some(base) = self.ring.iter().find(|s| s.epoch == since_epoch) else {
            let oldest_available = self.ring.front().map_or(DomEpoch(0), |s| s.epoch);
            return Err(DiffError::EpochExpired { oldest_available });
        };

        Ok(compute_diff(base, latest))
    }
}

pub fn compute_diff(base: &SemanticSnapshot, next: &SemanticSnapshot) -> SemanticDiff {
    let base_map: HashMap<AgentNodeId, &SemanticNode> =
        base.nodes.iter().map(|n| (n.id, n)).collect();
    let next_map: HashMap<AgentNodeId, &SemanticNode> =
        next.nodes.iter().map(|n| (n.id, n)).collect();

    let mut added = Vec::new();
    let mut updated = Vec::new();
    let mut removed = Vec::new();

    for node in &next.nodes {
        match base_map.get(&node.id) {
            None => added.push(node.clone()),
            Some(old) if !semantically_equal(old, node) => updated.push(node.clone()),
            Some(_) => {}
        }
    }

    for node in &base.nodes {
        if !next_map.contains_key(&node.id) {
            removed.push(node.id);
        }
    }

    SemanticDiff {
        base_epoch: base.epoch,
        new_epoch: next.epoch,
        added,
        updated,
        removed,
    }
}

fn semantically_equal(a: &SemanticNode, b: &SemanticNode) -> bool {
    a.parent == b.parent
        && a.role == b.role
        && a.name == b.name
        && a.value == b.value
        && a.href == b.href
        && a.visibility == b.visibility
        && a.interactive == b.interactive
        && a.disabled == b.disabled
        && a.focused == b.focused
        && a.checked == b.checked
        // Actionability is part of the node's contract
        // (PR4): an overlay appearing over a button must
        // surface as an updated node in the diff, or the
        // agent would keep acting on the stale claim.
        && a.actionable == b.actionable
        && a.occluded_by == b.occluded_by
        && rects_close(a.bounds, b.bounds, 1.0)
}

#[inline]
fn rects_close(a: Rect, b: Rect, eps: f32) -> bool {
    (a.x - b.x).abs() <= eps
        && (a.y - b.y).abs() <= eps
        && (a.width - b.width).abs() <= eps
        && (a.height - b.height).abs() <= eps
}
