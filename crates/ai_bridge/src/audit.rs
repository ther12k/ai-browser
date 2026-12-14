//! Owner-side audit of policy decisions and takeover input. Not an IPC type.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const CAPACITY: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalSource {
    AgentAutoAllow,
    HumanConfirmation,
    HumanTakeover,
    /// Ordinary GUI browsing input (Idle/Finished): human, but
    /// no agent handoff was in effect (Dot #159 loop1 P2-02).
    HumanGuiInput,
    HarnessConfirmation,
    PolicyHardDeny,
    /// Modal channel closed/stale-dropped: no approver answered,
    /// so no human/harness voice may be recorded (P2-01).
    ChannelUnavailable,
}

/// Shell phase at human-input receipt, captured by the GUI
/// owner — never page/agent data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HumanInputContext {
    #[default]
    Gui,
    Takeover,
}

impl HumanInputContext {
    pub(crate) fn source(self) -> ApprovalSource {
        match self {
            Self::Gui => ApprovalSource::HumanGuiInput,
            Self::Takeover => ApprovalSource::HumanTakeover,
        }
    }
}

/// Configured by the modal channel owner, never by page or agent data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConfirmationApprover {
    Human,
    #[default]
    Harness,
}

impl ConfirmationApprover {
    pub(crate) fn source(self) -> ApprovalSource {
        match self {
            Self::Human => ApprovalSource::HumanConfirmation,
            Self::Harness => ApprovalSource::HarnessConfirmation,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuditOutcome {
    AutoAllowed,
    Approved,
    Rejected,
    Denied,
    HumanInput,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuditRecord {
    pub seq: u64,
    pub source: ApprovalSource,
    pub outcome: AuditOutcome,
    pub action_kind: &'static str,
}

#[derive(Default)]
struct AuditState {
    last_seq: u64,
    records: VecDeque<AuditRecord>,
}

/// Clones share a bounded, chronological ring and its sequence counter.
#[derive(Clone, Default)]
pub struct AuditLog(Arc<Mutex<AuditState>>);

impl AuditLog {
    /// `kind` must be a static operation label, never page or approval-key data.
    pub fn record(&self, source: ApprovalSource, outcome: AuditOutcome, kind: &'static str) {
        let seq = {
            let mut state = self.0.lock().expect("audit log lock");
            state.last_seq += 1;
            let seq = state.last_seq;
            if state.records.len() == CAPACITY {
                state.records.pop_front();
            }
            state.records.push_back(AuditRecord {
                seq,
                source,
                outcome,
                action_kind: kind,
            });
            seq
        };
        tracing::info!(seq, ?source, ?outcome, kind);
    }

    pub fn records(&self) -> Vec<AuditRecord> {
        self.0
            .lock()
            .expect("audit log lock")
            .records
            .iter()
            .copied()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.0.lock().expect("audit log lock").records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_ring_evicts_oldest_and_keeps_monotonic_sequence() {
        let log = AuditLog::default();
        assert!(log.is_empty());
        let writer = log.clone();
        for _ in 0..259 {
            writer.record(
                ApprovalSource::AgentAutoAllow,
                AuditOutcome::AutoAllowed,
                "click",
            );
        }
        assert_eq!(log.len(), 256);
        assert_eq!(
            log.records(),
            (4..=259)
                .map(|seq| AuditRecord {
                    seq,
                    source: ApprovalSource::AgentAutoAllow,
                    outcome: AuditOutcome::AutoAllowed,
                    action_kind: "click",
                })
                .collect::<Vec<_>>()
        );
    }
}
