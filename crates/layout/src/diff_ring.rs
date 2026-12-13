use ipc_proto::messages::DiffError;
use ipc_proto::types::{
    AgentNodeId, DomEpoch, LayoutPaintEpoch, NavigationId, Rect, SemanticDiff, SemanticNode,
    SemanticSnapshot, SnapshotEpochs,
};
use std::collections::HashSet;
use std::collections::{HashMap, VecDeque};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitReport {
    pub epoch: DomEpoch,
    pub changed: bool,
    pub interactive_nodes_changed: bool,
}

/// One committed observation plus the identity metadata
/// the pinned snapshot shape cannot carry (ADR-0075):
/// the layout epoch it was extracted at, its navigation,
/// and its readonly node ids. A diff base is the full
/// (dom, layout, navigation) triple, never the DOM epoch
/// alone.
#[derive(Debug, Clone)]
struct HistoryEntry {
    snapshot: SemanticSnapshot,
    layout_epoch: LayoutPaintEpoch,
    navigation_id: NavigationId,
    readonly_nodes: Vec<AgentNodeId>,
}

pub struct SemanticHistory {
    capacity: usize,
    ring: VecDeque<HistoryEntry>,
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
        self.ring.back().map(|e| &e.snapshot)
    }

    /// Legacy commit without identity metadata (unit
    /// tests / bare layout): layout epoch mirrors the DOM
    /// epoch and navigation is the unknown id, so an
    /// epoch-pair diff still resolves deterministically.
    pub fn commit(&mut self, snapshot: SemanticSnapshot) -> CommitReport {
        let layout = LayoutPaintEpoch(snapshot.epoch.0);
        self.commit_observed(snapshot, layout, NavigationId(0), Vec::new())
    }

    pub fn commit_observed(
        &mut self,
        snapshot: SemanticSnapshot,
        layout_epoch: LayoutPaintEpoch,
        navigation_id: NavigationId,
        readonly_nodes: Vec<AgentNodeId>,
    ) -> CommitReport {
        let (changed, interactive_changed) = match self.ring.back() {
            None => (true, snapshot.nodes.iter().any(|n| n.interactive)),
            Some(prev) => {
                let diff = compute_diff_observed(
                    &prev.snapshot,
                    &prev.readonly_nodes,
                    &snapshot,
                    &readonly_nodes,
                );
                let any_change =
                    !diff.added.is_empty() || !diff.updated.is_empty() || !diff.removed.is_empty();

                let interactive_hit = diff.added.iter().any(|n| n.interactive)
                    || diff.updated.iter().any(|n| n.interactive)
                    || prev
                        .snapshot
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
        self.ring.push_back(HistoryEntry {
            snapshot,
            layout_epoch,
            navigation_id,
            readonly_nodes,
        });

        CommitReport {
            epoch,
            changed,
            interactive_nodes_changed: interactive_changed,
        }
    }

    pub fn diff_since(&self, since_epoch: DomEpoch) -> Result<SemanticDiff, DiffError> {
        // Legacy epoch-only path (bare-layout unit tests):
        // unknown navigation on both sides is its whole
        // contract. The observed path below refuses
        // NavigationId(0) outright (Dot P3 on PR #93).
        self.diff_since_inner(
            SnapshotEpochs {
                dom: since_epoch,
                layout: LayoutPaintEpoch(since_epoch.0),
            },
            NavigationId(0),
            true,
        )
    }

    /// Layout- and navigation-aware diff (ADR-0075). The
    /// base must match the full epoch pair within the
    /// same navigation: a scroll/resize-only advance
    /// (same DOM epoch, newer layout epoch) diffs against
    /// the exact geometry the agent saw, a readonly-only
    /// mutation surfaces as an updated node, and a base
    /// from a previous navigation is refused outright.
    pub fn diff_since_observed(
        &self,
        since: SnapshotEpochs,
        since_navigation: NavigationId,
    ) -> Result<SemanticDiff, DiffError> {
        self.diff_since_inner(since, since_navigation, false)
    }

    fn diff_since_inner(
        &self,
        since: SnapshotEpochs,
        since_navigation: NavigationId,
        allow_unknown_navigation: bool,
    ) -> Result<SemanticDiff, DiffError> {
        let Some(latest) = self.ring.back() else {
            return Err(DiffError::EpochExpired {
                oldest_available: DomEpoch(0),
            });
        };
        // Unknown identity never binds an observed diff
        // (Dot P3 on PR #93): fall back to a full snapshot
        // instead of matching NavigationId(0) == (0).
        if (!allow_unknown_navigation && since_navigation == NavigationId(0))
            || since_navigation != latest.navigation_id
        {
            return Err(DiffError::NavigationChanged {
                base: since_navigation,
                current: latest.navigation_id,
            });
        }
        if since.dom == latest.snapshot.epoch && since.layout == latest.layout_epoch {
            return Ok(SemanticDiff {
                base_epoch: since.dom,
                new_epoch: latest.snapshot.epoch,
                added: Vec::new(),
                updated: Vec::new(),
                removed: Vec::new(),
            });
        }
        let Some(base) = self
            .ring
            .iter()
            // The base ENTRY itself must belong to the
            // claimed navigation (Dot P2-02 on PR #93):
            // an epoch pair committed by a previous
            // document (same-URL reload race) is not a
            // valid base even when the latest entry and
            // the claim agree on the new navigation.
            .find(|e| {
                e.navigation_id == since_navigation
                    && e.snapshot.epoch == since.dom
                    && e.layout_epoch == since.layout
            })
        else {
            let oldest_available = self.ring.front().map_or(DomEpoch(0), |e| e.snapshot.epoch);
            return Err(DiffError::EpochExpired { oldest_available });
        };
        Ok(compute_diff_observed(
            &base.snapshot,
            &base.readonly_nodes,
            &latest.snapshot,
            &latest.readonly_nodes,
        ))
    }
}

pub fn compute_diff(base: &SemanticSnapshot, next: &SemanticSnapshot) -> SemanticDiff {
    compute_diff_observed(base, &[], next, &[])
}

/// Diff including readonly membership (ADR-0075): a node
/// whose only change is gaining/losing `readonly` is an
/// updated node, so the agent never types into a field
/// that silently locked (or misses one that unlocked).
pub fn compute_diff_observed(
    base: &SemanticSnapshot,
    base_readonly: &[AgentNodeId],
    next: &SemanticSnapshot,
    next_readonly: &[AgentNodeId],
) -> SemanticDiff {
    let base_ro: HashSet<AgentNodeId> = base_readonly.iter().copied().collect();
    let next_ro: HashSet<AgentNodeId> = next_readonly.iter().copied().collect();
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
            Some(old)
                if !semantically_equal(old, node)
                    || base_ro.contains(&node.id) != next_ro.contains(&node.id) =>
            {
                updated.push(node.clone())
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use ipc_proto::types::{SemanticRole, TaintedText, VisibilityState};

    fn node(id: u32, x: f32) -> SemanticNode {
        SemanticNode {
            id: AgentNodeId(id),
            parent: None,
            role: SemanticRole::TextInput { is_password: false },
            name: TaintedText::from_untrusted("Field".to_string()),
            value: None,
            href: None,
            bounds: Rect {
                x,
                y: 0.0,
                width: 100.0,
                height: 20.0,
            },
            visibility: VisibilityState::Visible,
            interactive: true,
            disabled: false,
            focused: false,
            checked: None,
            actionable: true,
            occluded_by: None,
        }
    }

    fn snap(epoch: u64, x: f32) -> SemanticSnapshot {
        SemanticSnapshot {
            epoch: DomEpoch(epoch),
            url: "https://example.test/".to_string(),
            title: TaintedText::from_untrusted("T".to_string()),
            viewport: Rect {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            },
            scroll_offset: (0.0, 0.0),
            nodes: vec![node(1, x)],
            has_opaque_canvas_or_webgl: false,
        }
    }

    #[test]
    fn diff_since_observed_layout_only_advance_diffs_exact_base() {
        // ADR-0075: same DOM epoch, newer layout epoch
        // (scroll/resize) — the diff must resolve against
        // the exact pair the agent saw, not expire or
        // silently return empty.
        let mut history = SemanticHistory::new(8);
        history.commit_observed(snap(3, 0.0), LayoutPaintEpoch(5), NavigationId(1), vec![]);
        history.commit_observed(snap(3, 40.0), LayoutPaintEpoch(6), NavigationId(1), vec![]);
        let diff = history
            .diff_since_observed(
                SnapshotEpochs {
                    dom: DomEpoch(3),
                    layout: LayoutPaintEpoch(5),
                },
                NavigationId(1),
            )
            .expect("layout-only diff resolves");
        assert_eq!(diff.updated.len(), 1);
        assert_eq!(diff.updated[0].bounds.x, 40.0);
        // A layout epoch never committed expires honestly.
        assert!(matches!(
            history.diff_since_observed(
                SnapshotEpochs {
                    dom: DomEpoch(3),
                    layout: LayoutPaintEpoch(4),
                },
                NavigationId(1),
            ),
            Err(DiffError::EpochExpired { .. })
        ));
    }

    #[test]
    fn diff_since_observed_readonly_only_change_surfaces_update() {
        let mut history = SemanticHistory::new(8);
        history.commit_observed(snap(3, 0.0), LayoutPaintEpoch(5), NavigationId(1), vec![]);
        let report = history.commit_observed(
            snap(4, 0.0),
            LayoutPaintEpoch(6),
            NavigationId(1),
            vec![AgentNodeId(1)],
        );
        assert!(report.changed, "readonly-only commit is a change");
        assert!(report.interactive_nodes_changed);
        let diff = history
            .diff_since_observed(
                SnapshotEpochs {
                    dom: DomEpoch(3),
                    layout: LayoutPaintEpoch(5),
                },
                NavigationId(1),
            )
            .expect("diff");
        assert_eq!(diff.updated.len(), 1);
        assert_eq!(diff.updated[0].id, AgentNodeId(1));
    }

    #[test]
    fn diff_since_observed_previous_navigation_refused() {
        // Same URL/epochs after a reload: node ids were
        // reallocated, so the old base must be refused.
        let mut history = SemanticHistory::new(8);
        history.commit_observed(snap(3, 0.0), LayoutPaintEpoch(5), NavigationId(1), vec![]);
        history.commit_observed(snap(4, 0.0), LayoutPaintEpoch(6), NavigationId(2), vec![]);
        assert_eq!(
            history.diff_since_observed(
                SnapshotEpochs {
                    dom: DomEpoch(3),
                    layout: LayoutPaintEpoch(5),
                },
                NavigationId(1),
            ),
            Err(DiffError::NavigationChanged {
                base: NavigationId(1),
                current: NavigationId(2),
            })
        );
    }

    #[test]
    fn diff_since_observed_old_document_epoch_pair_refused() {
        // Dot P2-02: same-URL reload race — the claimed
        // base pair exists in the ring but was committed
        // by the PREVIOUS document, while claim and
        // latest agree on the new navigation. The old
        // entry must not serve as the diff base.
        let mut history = SemanticHistory::new(8);
        history.commit_observed(snap(3, 0.0), LayoutPaintEpoch(5), NavigationId(1), vec![]);
        history.commit_observed(snap(4, 0.0), LayoutPaintEpoch(6), NavigationId(2), vec![]);
        assert!(matches!(
            history.diff_since_observed(
                SnapshotEpochs {
                    dom: DomEpoch(3),
                    layout: LayoutPaintEpoch(5)
                },
                NavigationId(2),
            ),
            Err(DiffError::EpochExpired { .. })
        ));
    }

    #[test]
    fn diff_since_observed_unknown_navigation_refused() {
        // Dot P3: NavigationId(0) is unknown and must
        // fail closed to a full snapshot, never match.
        let mut history = SemanticHistory::new(8);
        history.commit_observed(snap(3, 0.0), LayoutPaintEpoch(5), NavigationId(1), vec![]);
        history.commit_observed(snap(4, 0.0), LayoutPaintEpoch(6), NavigationId(1), vec![]);
        assert!(matches!(
            history.diff_since_observed(
                SnapshotEpochs {
                    dom: DomEpoch(3),
                    layout: LayoutPaintEpoch(5)
                },
                NavigationId(0),
            ),
            Err(DiffError::NavigationChanged {
                base: NavigationId(0),
                ..
            })
        ));
    }

    #[test]
    fn diff_since_observed_readonly_removal_surfaces_update() {
        // Losing readonly (field unlocks) is a diff
        // update just like gaining it.
        let mut history = SemanticHistory::new(8);
        history.commit_observed(
            snap(3, 0.0),
            LayoutPaintEpoch(5),
            NavigationId(1),
            vec![AgentNodeId(1)],
        );
        history.commit_observed(snap(4, 0.0), LayoutPaintEpoch(6), NavigationId(1), vec![]);
        let diff = history
            .diff_since_observed(
                SnapshotEpochs {
                    dom: DomEpoch(3),
                    layout: LayoutPaintEpoch(5),
                },
                NavigationId(1),
            )
            .expect("diff");
        assert_eq!(diff.updated.len(), 1);
        assert_eq!(diff.updated[0].id, AgentNodeId(1));
    }
}
