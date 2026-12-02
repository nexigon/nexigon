//! States of the device and of its checks across reports.
//!
//! [`carry`] compares a new report with the previous one. It carries over since
//! while the device and each node keep their states or wait for evidence during
//! boot grace, and records changes to the device and its checks. After a
//! restart, the agent continues with the report in
//! Nexigon Hub, so that it needs no local state.

use nexigon_api::types::system_runtime::SystemRuntimeHealthChange;
use nexigon_api::types::system_runtime::SystemRuntimeHealthNode;
use nexigon_api::types::system_runtime::SystemRuntimeHealthProblem;
use nexigon_api::types::system_runtime::SystemRuntimeHealthState;
use nexigon_api::types::system_runtime::SystemRuntimeReport;

use system_runtime_spec::HealthState;

use super::report::device_state;
use super::report::is_aggregate;
use super::report::node_state;
use super::report::reported_state;

/// Default number of changes that a report keeps.
pub(crate) const DEFAULT_MAX_CHANGES: usize = 20;

/// Carry the history of `previous` into `report` and return the new changes.
///
/// Without a previous report, the report starts without history. Aggregate
/// nodes do not get their own change entries. Device history applies even when
/// an aggregate node determines the device's health.
pub(crate) fn carry(
    previous: Option<&SystemRuntimeReport>,
    report: &mut SystemRuntimeReport,
) -> Vec<SystemRuntimeHealthChange> {
    let Some(previous) = previous else {
        return Vec::new();
    };
    let at = report.evaluated_at;
    let mut changes = Vec::new();
    let state = reported_state(device_state(&report.device));
    let previous_state = last_state(
        device_is_pending(previous),
        &previous.device.state_before_pending,
        device_state(&previous.device),
    );
    if device_is_pending(report) {
        report.device.state_before_pending = previous_state;
        report.device.since = previous.device.since;
    } else if previous_state
        .as_ref()
        .is_none_or(|previous| previous == &state)
    {
        report.device.since = previous.device.since;
    } else {
        report.device.since = Some(at);
        changes.push(SystemRuntimeHealthChange {
            at,
            node: None,
            label: None,
            state,
            previous: previous_state,
        });
    }
    for node in report.health_nodes.iter_mut() {
        let state = node_state(node);
        let previous_node = previous
            .health_nodes
            .iter()
            .find(|candidate| candidate.id == node.id);
        let previous_state = previous_node.and_then(|previous| {
            last_state(
                node_is_pending(previous),
                &previous.state_before_pending,
                node_state(previous),
            )
        });
        if node_is_pending(node) {
            node.state_before_pending = previous_state;
            node.since = previous_node.and_then(|previous| previous.since);
            continue;
        }
        let current = reported_state(state);
        let changed = match previous_state.as_ref() {
            Some(previous) if previous == &current => {
                node.since = previous_node.and_then(|previous| previous.since);
                false
            }
            Some(_) => {
                node.since = Some(at);
                true
            }
            None => state != HealthState::Healthy,
        };
        if changed && !is_aggregate(node) {
            changes.push(SystemRuntimeHealthChange {
                at,
                node: Some(node.id.clone()),
                label: node.label.clone(),
                state: current,
                previous: previous_state,
            });
        }
    }
    let mut history = changes.clone();
    history.extend(previous.changes.iter().flatten().cloned());
    history.truncate(DEFAULT_MAX_CHANGES);
    report.changes = (!history.is_empty()).then(|| history.into());
    changes
}

/// Find the state to compare against, skipping pending evaluations.
fn last_state(
    pending: bool,
    state_before_pending: &Option<SystemRuntimeHealthState>,
    state: HealthState,
) -> Option<SystemRuntimeHealthState> {
    if pending {
        state_before_pending.clone()
    } else {
        Some(reported_state(state))
    }
}

/// A device waits for evidence if it is unknown solely due to pending checks.
fn device_is_pending(report: &SystemRuntimeReport) -> bool {
    device_state(&report.device) == HealthState::Unknown
        && !report.device.issues.is_empty()
        && report.device.issues.iter().all(|id| {
            report
                .health_nodes
                .iter()
                .find(|node| node.id == *id)
                .is_some_and(node_is_pending)
        })
}

fn node_is_pending(node: &SystemRuntimeHealthNode) -> bool {
    matches!(node.problem, Some(SystemRuntimeHealthProblem::Pending))
}

#[cfg(test)]
mod tests {
    use nexigon_api::types::system_runtime::SystemRuntimeAnswer;
    use nexigon_api::types::system_runtime::SystemRuntimeDeviceHealth;
    use nexigon_api::types::system_runtime::SystemRuntimeHealthNode;
    use nexigon_api::types::system_runtime::SystemRuntimeHealthProblem;
    use nexigon_api::types::system_runtime::SystemRuntimeHealthRule;
    use nexigon_api::types::system_runtime::SystemRuntimeHealthState;
    use nexigon_api::types::system_runtime::SystemRuntimeReport;

    use super::DEFAULT_MAX_CHANGES;
    use super::carry;

    /// The device and its checks keep the time of their last change across
    /// reports, changed checks are recorded newest first, and the history is
    /// bounded.
    #[test]
    fn history_follows_the_states_across_reports() {
        let first = report(1, "yes", &[("upload", "yes"), ("app", "yes")]);
        let mut second = report(2, "yes", &[("upload", "no"), ("app", "no")]);
        let mut third = report(3, "yes", &[("upload", "no"), ("app", "no")]);

        let first_changes = carry(None, &mut first.clone());
        let second_changes = carry(Some(&first), &mut second);
        let third_changes = carry(Some(&second), &mut third);

        assert!(first_changes.is_empty());
        // Only the check, not the aggregate node `app`, is recorded.
        assert_eq!(second_changes.len(), 2);
        assert!(second_changes[0].node.is_none());
        assert_eq!(second_changes[1].node.as_deref(), Some("upload"));
        assert!(matches!(
            second_changes[1].state,
            SystemRuntimeHealthState::Degraded
        ));
        assert!(third_changes.is_empty());
        assert_eq!(third.device.since, second.device.since);
        assert_eq!(third.health_nodes[0].since, Some(timestamp(2)));
        assert_eq!(third.changes.as_ref().map(|changes| changes.len()), Some(2));

        let mut flapping = third;
        for index in 0..DEFAULT_MAX_CHANGES as i64 {
            let healthy = if index % 2 == 0 { "yes" } else { "no" };
            let mut next = report(4 + index, "yes", &[("upload", healthy), ("app", healthy)]);
            carry(Some(&flapping), &mut next);
            flapping = next;
        }
        assert_eq!(
            flapping.changes.map(|changes| changes.len()),
            Some(DEFAULT_MAX_CHANGES)
        );
    }

    /// Pending reports survive an agent restart without resetting since or
    /// producing changes for checks that return to their prior state.
    #[test]
    fn reboot_preserves_health_history() {
        let mut before = report(10, "yes", &[("upload", "yes")]);
        before.device.since = Some(timestamp(3));
        before.health_nodes[0].since = Some(timestamp(4));

        let mut waiting = pending_report(11);
        assert!(carry(Some(&before), &mut waiting).is_empty());
        assert_eq!(waiting.device.since, before.device.since);
        assert_eq!(waiting.health_nodes[0].since, before.health_nodes[0].since);

        let stored = serde_json::to_string(&waiting).unwrap();
        let restored = serde_json::from_str(&stored).unwrap();
        let mut still_waiting = pending_report(12);
        assert!(carry(Some(&restored), &mut still_waiting).is_empty());

        let mut after = report(13, "yes", &[("upload", "yes")]);
        assert!(carry(Some(&still_waiting), &mut after).is_empty());
        assert_eq!(after.device.since, before.device.since);
        assert_eq!(after.health_nodes[0].since, before.health_nodes[0].since);
        assert!(after.changes.is_none());
    }

    /// The end of boot grace compares against the last state before pending,
    /// even if the check's new state is also unknown.
    #[test]
    fn records_one_change_when_grace_expires() {
        let before = report(10, "yes", &[("upload", "yes")]);
        let mut waiting = pending_report(11);
        assert!(carry(Some(&before), &mut waiting).is_empty());

        let mut after = pending_report(12);
        after.health_nodes[0].problem = Some(SystemRuntimeHealthProblem::Missing);
        let changes = carry(Some(&waiting), &mut after);
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].node, None);
        assert_eq!(changes[1].node.as_deref(), Some("upload"));
        for change in changes {
            assert_eq!(change.previous, Some(SystemRuntimeHealthState::Healthy));
            assert_eq!(change.state, SystemRuntimeHealthState::Unknown);
            assert_eq!(change.at, timestamp(12));
        }
        assert_eq!(after.device.since, Some(timestamp(12)));
        assert_eq!(after.health_nodes[0].since, Some(timestamp(12)));

        let mut next = pending_report(13);
        next.health_nodes[0].problem = Some(SystemRuntimeHealthProblem::Missing);
        assert!(carry(Some(&after), &mut next).is_empty());
        assert_eq!(next.changes.unwrap().len(), 2);
    }

    /// A device with an unrelated issue records a state change even while
    /// another check is pending.
    #[test]
    fn missing_issue_is_not_pending() {
        let before = report(10, "yes", &[("upload", "yes")]);
        let mut waiting = pending_report(11);
        waiting.device.issues = vec!["upload".into(), "absent".into()].into();

        let changes = carry(Some(&before), &mut waiting);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].node, None);
        assert_eq!(changes[0].state, SystemRuntimeHealthState::Unknown);
        assert_eq!(waiting.device.since, Some(timestamp(11)));
    }

    /// The first pending report does not establish a baseline for history.
    #[test]
    fn first_check_result_sets_the_initial_state() {
        let mut waiting = pending_report(10);
        assert!(carry(None, &mut waiting).is_empty());
        let mut after = report(11, "yes", &[("upload", "yes")]);
        assert!(carry(Some(&waiting), &mut after).is_empty());
        assert!(after.device.since.is_none());
        assert!(after.health_nodes[0].since.is_none());
    }

    fn pending_report(at: i64) -> SystemRuntimeReport {
        let mut report = report(at, "unknown", &[("upload", "unknown")]);
        report.device.healthy = SystemRuntimeAnswer::Unknown;
        report.device.issues = vec!["upload".into()].into();
        report.health_nodes[0].usable = SystemRuntimeAnswer::Unknown;
        report.health_nodes[0].problem = Some(SystemRuntimeHealthProblem::Pending);
        report
    }

    fn report(at: i64, usable: &str, nodes: &[(&str, &str)]) -> SystemRuntimeReport {
        let device_healthy = if nodes.iter().all(|(_, healthy)| *healthy == "yes") {
            SystemRuntimeAnswer::Yes
        } else {
            SystemRuntimeAnswer::No
        };
        SystemRuntimeReport {
            format_version: None,
            spec_version: "1.0".into(),
            evaluated_at: timestamp(at),
            device: SystemRuntimeDeviceHealth {
                node: None,
                usable: answer(usable),
                healthy: device_healthy,
                since: None,
                state_before_pending: None,
                issues: Default::default(),
            },
            health_nodes: nodes
                .iter()
                .map(|(id, healthy)| SystemRuntimeHealthNode {
                    id: (*id).into(),
                    label: None,
                    owner: None,
                    components: None,
                    rule: if *id == "app" {
                        SystemRuntimeHealthRule::Aggregate(
                            nexigon_api::types::system_runtime::SystemRuntimeAggregationRule {
                                min_usable: 1,
                                min_healthy: 1,
                            },
                        )
                    } else {
                        SystemRuntimeHealthRule::Observed
                    },
                    usable: SystemRuntimeAnswer::Yes,
                    healthy: answer(healthy),
                    inputs: None,
                    problem: None,
                    message: None,
                    observed_at: None,
                    value: None,
                    since: None,
                    state_before_pending: None,
                })
                .collect(),
            components: Default::default(),
            consistent: true,
            compatibility_problems: Default::default(),
            diagnostics: Default::default(),
            changes: None,
        }
    }

    fn answer(value: &str) -> SystemRuntimeAnswer {
        match value {
            "yes" => SystemRuntimeAnswer::Yes,
            "no" => SystemRuntimeAnswer::No,
            _ => SystemRuntimeAnswer::Unknown,
        }
    }

    fn timestamp(seconds: i64) -> nexigon_api::types::datetime::Timestamp {
        jiff::Timestamp::from_second(seconds).unwrap().into()
    }
}
