//! Evaluation of the records on the device into a [`SystemRuntimeReport`].
//!
//! [`evaluate`] reads the records below a root directory, checks the
//! compatibility of the components, and evaluates the health graph at the
//! current time. The report combines the results with the records they concern,
//! such as the labels of health nodes, so that readers need no other records.
//! [`HealthState`] summarizes answers, also for `dev.nexigon.system.health`,
//! and [`ReportKey`] identifies the results that warrant publishing a new
//! report.

use std::path::Path;

use nexigon_api::types::datetime::Timestamp;
use nexigon_api::types::properties::DeviceHealthStatus;
use nexigon_api::types::system_runtime::SystemRuntimeAggregationRule;
use nexigon_api::types::system_runtime::SystemRuntimeAnswer;
use nexigon_api::types::system_runtime::SystemRuntimeCapability;
use nexigon_api::types::system_runtime::SystemRuntimeCapabilitySelector;
use nexigon_api::types::system_runtime::SystemRuntimeCompatibilityProblem;
use nexigon_api::types::system_runtime::SystemRuntimeComponent;
use nexigon_api::types::system_runtime::SystemRuntimeConflict;
use nexigon_api::types::system_runtime::SystemRuntimeDeviceHealth;
use nexigon_api::types::system_runtime::SystemRuntimeDiagnostic;
use nexigon_api::types::system_runtime::SystemRuntimeDiagnosticSeverity;
use nexigon_api::types::system_runtime::SystemRuntimeDuplicateClaim;
use nexigon_api::types::system_runtime::SystemRuntimeDuplicateComponent;
use nexigon_api::types::system_runtime::SystemRuntimeHealthInput;
use nexigon_api::types::system_runtime::SystemRuntimeHealthNode;
use nexigon_api::types::system_runtime::SystemRuntimeHealthProblem;
use nexigon_api::types::system_runtime::SystemRuntimeHealthRule;
use nexigon_api::types::system_runtime::SystemRuntimeHealthState;
use nexigon_api::types::system_runtime::SystemRuntimeInputMode;
use nexigon_api::types::system_runtime::SystemRuntimeMetricBound;
use nexigon_api::types::system_runtime::SystemRuntimeMetricRange;
use nexigon_api::types::system_runtime::SystemRuntimeRecordKind;
use nexigon_api::types::system_runtime::SystemRuntimeReport;
use nexigon_api::types::system_runtime::SystemRuntimeThresholdRule;
use nexigon_api::types::system_runtime::SystemRuntimeUnmetRequirement;
use system_runtime_spec::HealthEvaluationOptions;
use system_runtime_spec::HealthInputs;
use system_runtime_spec::HealthIssue;
use system_runtime_spec::HealthState;
use system_runtime_spec::Records;
use system_runtime_spec::SPEC_VERSION;
use system_runtime_spec::types::common::Diagnostic;
use system_runtime_spec::types::common::DiagnosticKind;
use system_runtime_spec::types::common::Severity;
use system_runtime_spec::types::component::CapabilityDeclaration;
use system_runtime_spec::types::component::CapabilitySelectorDeclaration;
use system_runtime_spec::types::component::CompatibilityProblem;
use system_runtime_spec::types::component::ComponentDeclaration;
use system_runtime_spec::types::health::Answer;
use system_runtime_spec::types::health::HealthClockSample;
use system_runtime_spec::types::health::HealthNodeResult;
use system_runtime_spec::types::health::HealthProblem;
use system_runtime_spec::types::health::HealthRule;
use system_runtime_spec::types::health::InputMode;
use system_runtime_spec::types::metric::MetricBound;
use system_runtime_spec::types::metric::MetricRange;

/// Default number of characters of a message that the report keeps.
const DEFAULT_MAX_MESSAGE_CHARS: usize = 1024;

/// Read and evaluate the records below `root` at the current time.
///
/// With `health_node`, the device has the answers of that node. Fails only if
/// the boot ID or the clocks cannot be read; problems with records become
/// diagnostics of the report.
#[tracing::instrument(level = "debug", skip(root))]
pub(crate) fn evaluate(
    root: &Path,
    health_node: Option<&str>,
    options: HealthEvaluationOptions,
) -> std::io::Result<SystemRuntimeReport> {
    let records = Records::discover(root);
    // The specification requires sampling the clock after collecting the records.
    let clock = HealthClockSample::now()?;
    let compatibility = records.check_compatibility();
    let health = records.evaluate_health_with_options(&clock.context, options);
    let mut diagnostics = Vec::new();
    for diagnostic in compatibility.diagnostics.iter().chain(&health.diagnostics) {
        if !diagnostics.contains(diagnostic) {
            diagnostics.push(diagnostic.clone());
        }
    }
    let inputs = records.effective_health_inputs();
    let health_nodes = health
        .results
        .iter()
        .map(|result| node_report(&records, &clock, result, &inputs))
        .collect::<Vec<_>>();
    let mut device = device_health(&health.results, health_node);
    device.issues = records
        .health_issues(&health, health_node)
        .into_iter()
        .map(|issue| match issue {
            HealthIssue::Node(result) => result.id.as_str().into(),
            HealthIssue::Missing(id) => id.into(),
        })
        .collect();
    Ok(SystemRuntimeReport {
        format_version: None,
        spec_version: SPEC_VERSION.into(),
        evaluated_at: timestamp(&clock.timestamp),
        device,
        health_nodes: health_nodes.into(),
        components: records.components().map(component).collect(),
        consistent: compatibility.consistent,
        compatibility_problems: compatibility
            .problems
            .iter()
            .map(compatibility_problem)
            .collect(),
        diagnostics: diagnostics.iter().map(diagnostic).collect(),
        changes: None,
    })
}

/// Summarize the answers of a node or device.
fn health_state(usable: &SystemRuntimeAnswer, healthy: &SystemRuntimeAnswer) -> HealthState {
    match (usable, healthy) {
        (_, SystemRuntimeAnswer::Yes) => HealthState::Healthy,
        (SystemRuntimeAnswer::Yes, _) => HealthState::Degraded,
        (SystemRuntimeAnswer::No, _) => HealthState::Unhealthy,
        (SystemRuntimeAnswer::Unknown, _) => HealthState::Unknown,
    }
}

pub(crate) fn node_state(node: &SystemRuntimeHealthNode) -> HealthState {
    health_state(&node.usable, &node.healthy)
}

pub(crate) fn device_state(device: &SystemRuntimeDeviceHealth) -> HealthState {
    health_state(&device.usable, &device.healthy)
}

/// Status in `dev.nexigon.system.health`.
pub(crate) fn device_status(state: HealthState) -> DeviceHealthStatus {
    match state {
        HealthState::Healthy => DeviceHealthStatus::Healthy,
        HealthState::Degraded => DeviceHealthStatus::Degraded,
        HealthState::Unhealthy => DeviceHealthStatus::Error,
        HealthState::Unknown => DeviceHealthStatus::Unknown,
    }
}

/// State in a System Runtime report.
pub(crate) fn reported_state(state: HealthState) -> SystemRuntimeHealthState {
    match state {
        HealthState::Healthy => SystemRuntimeHealthState::Healthy,
        HealthState::Degraded => SystemRuntimeHealthState::Degraded,
        HealthState::Unhealthy => SystemRuntimeHealthState::Unhealthy,
        HealthState::Unknown => SystemRuntimeHealthState::Unknown,
    }
}

/// Whether a node derives its answers from other nodes.
pub(crate) fn is_aggregate(node: &SystemRuntimeHealthNode) -> bool {
    matches!(node.rule, SystemRuntimeHealthRule::Aggregate(_))
}

/// Results of a report that warrant publishing it again when they change.
///
/// Excludes the time of the evaluation and the measured values, observation
/// times, and messages of evidence, which change with every check even if its
/// answers do not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReportKey(Vec<u8>);

impl ReportKey {
    /// Identify the results of `report`.
    pub(crate) fn of(report: &SystemRuntimeReport) -> Self {
        let mut stable = report.clone();
        stable.evaluated_at = Timestamp::UNIX_EPOCH;
        for node in stable.health_nodes.iter_mut() {
            node.message = None;
            node.observed_at = None;
            node.value = None;
        }
        Self(serde_json::to_vec(&stable).expect("reports consist of JSON-serializable values"))
    }
}

/// Answers of the device: those of `health_node` or the conjunction of the roots.
fn device_health(
    results: &[HealthNodeResult],
    health_node: Option<&str>,
) -> SystemRuntimeDeviceHealth {
    let (usable, healthy) = match health_node {
        Some(id) => results
            .iter()
            .find(|result| result.id.as_str() == id)
            .map_or((Answer::Unknown, Answer::Unknown), |result| {
                (result.usable, result.healthy)
            }),
        None => {
            let roots = results
                .iter()
                .filter(|result| {
                    !results
                        .iter()
                        .any(|other| other.inputs.iter().any(|input| input == &result.id))
                })
                .collect::<Vec<_>>();
            // A graph without roots says nothing about the device, while the
            // conjunction of no answers would make it healthy.
            if roots.is_empty() {
                (Answer::Unknown, Answer::Unknown)
            } else {
                (
                    conjunction(roots.iter().map(|root| root.usable)),
                    conjunction(roots.iter().map(|root| root.healthy)),
                )
            }
        }
    };
    SystemRuntimeDeviceHealth {
        node: health_node.map(Into::into),
        usable: answer(usable),
        healthy: answer(healthy),
        since: None,
        state_before_pending: None,
        issues: Default::default(),
    }
}

/// Conjunction of answers in three-valued logic.
fn conjunction(answers: impl IntoIterator<Item = Answer>) -> Answer {
    let mut result = Answer::Yes;
    for answer in answers {
        match answer {
            Answer::No => return Answer::No,
            Answer::Unknown => result = Answer::Unknown,
            Answer::Yes => {}
        }
    }
    result
}

/// Combine the result of a node with its definition.
fn node_report(
    records: &Records,
    clock: &HealthClockSample,
    result: &HealthNodeResult,
    effective_inputs: &HealthInputs,
) -> SystemRuntimeHealthNode {
    let definition = records.health_nodes().find(|node| node.id == result.id);
    let mut node = SystemRuntimeHealthNode {
        id: result.id.as_str().into(),
        label: definition
            .and_then(|node| node.label.clone())
            .map(Into::into),
        owner: result.owner.clone().map(Into::into),
        components: definition
            .and_then(|node| node.components.clone())
            .map(|components| components.into_iter().map(Into::into).collect()),
        rule: SystemRuntimeHealthRule::Observed,
        usable: answer(result.usable),
        healthy: answer(result.healthy),
        inputs: None,
        problem: result.problem.map(health_problem),
        message: result.message.as_deref().map(shorten).map(Into::into),
        observed_at: clock
            .estimate_result_timestamp(result, &clock.context)
            .map(|estimate| timestamp(&estimate)),
        value: result.value,
        since: None,
        state_before_pending: None,
    };
    match definition.and_then(|node| node.rule.as_ref()) {
        Some(HealthRule::Threshold(rule)) => {
            let metric = records.metrics().find(|metric| metric.id == rule.metric);
            node.rule = SystemRuntimeHealthRule::Threshold(SystemRuntimeThresholdRule {
                metric: rule.metric.as_str().into(),
                metric_label: metric
                    .and_then(|metric| metric.label.clone())
                    .map(Into::into),
                unit: rule
                    .unit
                    .clone()
                    .or_else(|| metric.map(|metric| metric.unit.clone()))
                    .map(Into::into),
                healthy: metric_range(&rule.healthy),
                usable: metric_range(&rule.usable),
            });
        }
        Some(HealthRule::Aggregate(rule)) => {
            let inputs = effective_inputs
                .get(result.id.as_str())
                .into_iter()
                .flatten();
            let counted = inputs
                .clone()
                .filter(|(_, mode)| *mode == InputMode::Counted)
                .count() as u64;
            let min_healthy = rule.min_healthy.unwrap_or(counted);
            node.rule = SystemRuntimeHealthRule::Aggregate(SystemRuntimeAggregationRule {
                min_usable: rule.min_usable.unwrap_or(min_healthy),
                min_healthy,
            });
            node.inputs = Some(
                inputs
                    .map(|(id, mode)| SystemRuntimeHealthInput {
                        node: id.as_str().into(),
                        mode: input_mode(*mode),
                    })
                    .collect(),
            );
        }
        // A node without a rule is an observed node. The reader also removes
        // rules of unknown types, which the node's problem then reports.
        Some(HealthRule::Observed(_)) | None => {}
    }
    node
}

fn component(declaration: &ComponentDeclaration) -> SystemRuntimeComponent {
    SystemRuntimeComponent {
        id: declaration.id.clone().into(),
        label: declaration.label.clone().map(Into::into),
        owner: declaration.owner.clone().map(Into::into),
        version: declaration.version.clone().map(Into::into),
        provides: declaration
            .provides
            .as_ref()
            .map(|provides| provides.iter().map(capability).collect()),
        requires: declaration
            .requires
            .as_ref()
            .map(|requires| requires.iter().map(selector).collect()),
        conflicts: declaration
            .conflicts
            .as_ref()
            .map(|conflicts| conflicts.iter().map(selector).collect()),
        claims: declaration.claims.as_ref().map(|claims| {
            claims
                .iter()
                .map(|claim| claim.id.clone().into())
                .collect::<Vec<_>>()
                .into()
        }),
    }
}

fn capability(capability: &CapabilityDeclaration) -> SystemRuntimeCapability {
    SystemRuntimeCapability {
        id: capability.id.clone().into(),
        version: capability.version.clone().map(Into::into),
        value: capability.value.clone().map(Into::into),
    }
}

fn selector(selector: &CapabilitySelectorDeclaration) -> SystemRuntimeCapabilitySelector {
    SystemRuntimeCapabilitySelector {
        id: selector.id.clone().into(),
        version: selector.version.clone().map(Into::into),
        value: selector.value.clone().map(Into::into),
    }
}

fn compatibility_problem(problem: &CompatibilityProblem) -> SystemRuntimeCompatibilityProblem {
    match problem {
        CompatibilityProblem::DuplicateComponent(problem) => {
            SystemRuntimeCompatibilityProblem::DuplicateComponent(SystemRuntimeDuplicateComponent {
                id: problem.id.clone().into(),
            })
        }
        CompatibilityProblem::DuplicateClaim(problem) => {
            SystemRuntimeCompatibilityProblem::DuplicateClaim(SystemRuntimeDuplicateClaim {
                id: problem.id.clone().into(),
                components: problem.components.iter().cloned().map(Into::into).collect(),
            })
        }
        CompatibilityProblem::UnsatisfiedRequirement(problem) => {
            SystemRuntimeCompatibilityProblem::UnsatisfiedRequirement(
                SystemRuntimeUnmetRequirement {
                    component: problem.component.clone().into(),
                    selector: selector(&problem.selector),
                },
            )
        }
        CompatibilityProblem::Conflict(problem) => {
            SystemRuntimeCompatibilityProblem::Conflict(SystemRuntimeConflict {
                component: problem.component.clone().into(),
                selector: selector(&problem.selector),
                provider: problem.provider.clone().into(),
                capability: capability(&problem.capability),
            })
        }
    }
}

fn diagnostic(diagnostic: &Diagnostic) -> SystemRuntimeDiagnostic {
    SystemRuntimeDiagnostic {
        severity: match diagnostic.severity {
            Severity::Error => SystemRuntimeDiagnosticSeverity::Error,
            Severity::Warning => SystemRuntimeDiagnosticSeverity::Warning,
        },
        kind: match diagnostic.kind {
            DiagnosticKind::ComponentDeclaration => SystemRuntimeRecordKind::ComponentDeclaration,
            DiagnosticKind::HealthNode => SystemRuntimeRecordKind::HealthNode,
            DiagnosticKind::HealthStatus => SystemRuntimeRecordKind::HealthStatus,
            DiagnosticKind::MetricDefinition => SystemRuntimeRecordKind::MetricDefinition,
            DiagnosticKind::MetricSample => SystemRuntimeRecordKind::MetricSample,
            DiagnosticKind::DirectoryConfig => SystemRuntimeRecordKind::DirectoryConfig,
        },
        message: shorten(&diagnostic.message).into(),
        path: diagnostic.path.clone().map(Into::into),
    }
}

fn metric_range(range: &MetricRange) -> SystemRuntimeMetricRange {
    SystemRuntimeMetricRange {
        lower: range.lower.as_ref().map(metric_bound),
        upper: range.upper.as_ref().map(metric_bound),
    }
}

fn metric_bound(bound: &MetricBound) -> SystemRuntimeMetricBound {
    SystemRuntimeMetricBound {
        value: bound.value,
        inclusive: bound.inclusive,
    }
}

fn answer(answer: Answer) -> SystemRuntimeAnswer {
    match answer {
        Answer::Yes => SystemRuntimeAnswer::Yes,
        Answer::No => SystemRuntimeAnswer::No,
        Answer::Unknown => SystemRuntimeAnswer::Unknown,
    }
}

fn input_mode(mode: InputMode) -> SystemRuntimeInputMode {
    match mode {
        InputMode::Counted => SystemRuntimeInputMode::Counted,
        InputMode::Mandatory => SystemRuntimeInputMode::Mandatory,
        InputMode::Optional => SystemRuntimeInputMode::Optional,
    }
}

fn health_problem(problem: HealthProblem) -> SystemRuntimeHealthProblem {
    match problem {
        HealthProblem::Missing => SystemRuntimeHealthProblem::Missing,
        HealthProblem::Pending => SystemRuntimeHealthProblem::Pending,
        HealthProblem::OtherBoot => SystemRuntimeHealthProblem::OtherBoot,
        HealthProblem::OwnerMismatch => SystemRuntimeHealthProblem::OwnerMismatch,
        HealthProblem::TagMismatch => SystemRuntimeHealthProblem::TagMismatch,
        HealthProblem::Future => SystemRuntimeHealthProblem::Future,
        HealthProblem::Expired => SystemRuntimeHealthProblem::Expired,
        HealthProblem::Conflict => SystemRuntimeHealthProblem::Conflict,
        HealthProblem::Cycle => SystemRuntimeHealthProblem::Cycle,
        HealthProblem::Unsupported => SystemRuntimeHealthProblem::Unsupported,
    }
}

/// Convert a timestamp of the Sidex version that the specification's crate
/// uses through its RFC 3339 representation, which both versions share.
fn timestamp(value: &impl std::fmt::Display) -> Timestamp {
    value
        .to_string()
        .parse::<jiff::Timestamp>()
        .expect("Sidex formats timestamps in RFC 3339")
        .into()
}

/// Keep [`DEFAULT_MAX_MESSAGE_CHARS`] characters and append an ellipsis when truncating.
fn shorten(message: &str) -> String {
    match message.char_indices().nth(DEFAULT_MAX_MESSAGE_CHARS) {
        Some((end, _)) => format!("{}…", &message[..end]),
        None => message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use nexigon_api::types::properties::DeviceHealthStatus;
    use nexigon_api::types::system_runtime::SystemRuntimeAnswer;
    use nexigon_api::types::system_runtime::SystemRuntimeCompatibilityProblem;
    use nexigon_api::types::system_runtime::SystemRuntimeHealthNode;
    use nexigon_api::types::system_runtime::SystemRuntimeHealthProblem;
    use nexigon_api::types::system_runtime::SystemRuntimeHealthRule;
    use nexigon_api::types::system_runtime::SystemRuntimeInputMode;
    use nexigon_api::types::system_runtime::SystemRuntimeReport;
    use serde_json::json;
    use system_runtime_spec::types::health::HealthContext;
    use tempfile::TempDir;

    use super::ReportKey;
    use super::device_state;
    use super::device_status;
    use super::evaluate;

    /// The report combines the results with the records: labels, rules,
    /// measured values, the modes of listed and attached inputs, the device's
    /// answers, compatibility problems, and diagnostics about broken files.
    #[test]
    fn report_combines_results_with_their_records() {
        let root = device(&[
            (
                "usr/lib/system-runtime/components/os.json",
                json!({"id": "os", "label": "System", "version": "5.2.0", "owner": "system",
                       "provides": [{"id": "compose", "version": "2.27.0"}]}),
            ),
            (
                "usr/lib/system-runtime/components/app.json",
                json!({"id": "app", "requires": [{"id": "compose", "version": ">=3"}]}),
            ),
            (
                "usr/lib/system-runtime/health/nodes/device.json",
                json!({"id": "device", "rule": {"type": "Aggregate", "inputs": [{"node": "thermal"}]}}),
            ),
            (
                "usr/lib/system-runtime/health/nodes/thermal.json",
                json!({"id": "thermal", "label": "Temperature", "rule": {"type": "Threshold",
                       "metric": "cpu.temperature",
                       "healthy": {"upper": {"value": 75, "inclusive": true}},
                       "usable": {"upper": {"value": 90, "inclusive": true}}}}),
            ),
            (
                "usr/lib/system-runtime/health/nodes/upload.json",
                json!({"id": "upload", "partOf": [{"node": "device", "mode": "Optional"}]}),
            ),
            (
                "usr/lib/system-runtime/metrics/definitions/temperature.json",
                json!({"id": "cpu.temperature", "label": "CPU temperature", "unit": "Cel"}),
            ),
        ]);
        let context = HealthContext::current().unwrap();
        write(
            root.path(),
            "run/system-runtime/metrics/samples/temperature.json",
            json!({"id": "cpu.temperature", "value": 80.5, "bootId": context.boot_id,
                   "observedAtMs": context.now_ms, "maxAgeMs": 600000}),
        );
        write(
            root.path(),
            "run/system-runtime/health/status/upload.json",
            json!({"id": "upload", "usable": "Yes", "healthy": "No", "bootId": context.boot_id,
                   "observedAtMs": context.now_ms, "maxAgeMs": 600000, "message": "Retrying"}),
        );
        std::fs::write(
            root.path()
                .join("usr/lib/system-runtime/components/broken.json"),
            "{",
        )
        .unwrap();

        let report = evaluate(root.path(), None, Default::default()).unwrap();

        let thermal = node(&report, "thermal");
        assert_eq!(thermal.label.as_deref(), Some("Temperature"));
        assert_eq!(thermal.value, Some(80.5));
        assert!(thermal.observed_at.is_some());
        assert!(matches!(thermal.healthy, SystemRuntimeAnswer::No));
        let SystemRuntimeHealthRule::Threshold(rule) = &thermal.rule else {
            panic!("expected a threshold rule");
        };
        assert_eq!(rule.metric_label.as_deref(), Some("CPU temperature"));
        assert_eq!(rule.unit.as_deref(), Some("Cel"));

        let device = node(&report, "device");
        let inputs = device.inputs.as_ref().unwrap();
        assert_eq!(inputs.len(), 2);
        assert!(matches!(inputs[0].mode, SystemRuntimeInputMode::Counted));
        assert!(matches!(inputs[1].mode, SystemRuntimeInputMode::Optional));
        let SystemRuntimeHealthRule::Aggregate(rule) = &device.rule else {
            panic!("expected an aggregate rule");
        };
        assert_eq!((rule.min_usable, rule.min_healthy), (1, 1));
        assert_eq!(node(&report, "upload").message.as_deref(), Some("Retrying"));

        assert!(matches!(report.device.usable, SystemRuntimeAnswer::Yes));
        assert!(matches!(report.device.healthy, SystemRuntimeAnswer::No));
        assert!(matches!(
            device_status(device_state(&report.device)),
            DeviceHealthStatus::Degraded
        ));

        assert_eq!(report.components.len(), 2);
        assert!(!report.consistent);
        assert!(matches!(
            report.compatibility_problems.as_slice(),
            [SystemRuntimeCompatibilityProblem::UnsatisfiedRequirement(problem)]
                if problem.component == "app"
        ));
        assert_eq!(report.diagnostics.len(), 1);
    }

    /// With a configured node, the device has its answers, and a missing node
    /// or an empty graph makes the device's health unknown, as does a check
    /// without a status record.
    #[test]
    fn device_health_follows_the_configured_node() {
        let root = device(&[
            (
                "usr/lib/system-runtime/health/nodes/commit.json",
                json!({"id": "commit", "rule": {"type": "Aggregate", "inputs": [{"node": "app"}]}}),
            ),
            (
                "usr/lib/system-runtime/health/nodes/other.json",
                json!({"id": "other", "rule": {"type": "Aggregate"}}),
            ),
            (
                "usr/lib/system-runtime/health/nodes/app.json",
                json!({"id": "app"}),
            ),
        ]);

        let configured = evaluate(root.path(), Some("other"), Default::default()).unwrap();
        let missing = evaluate(root.path(), Some("absent"), Default::default()).unwrap();
        let roots = evaluate(root.path(), None, Default::default()).unwrap();
        let empty = evaluate(TempDir::new().unwrap().path(), None, Default::default()).unwrap();

        assert!(matches!(
            device_status(device_state(&configured.device)),
            DeviceHealthStatus::Healthy
        ));
        assert_eq!(configured.device.node.as_deref(), Some("other"));
        assert!(matches!(
            device_status(device_state(&missing.device)),
            DeviceHealthStatus::Unknown
        ));
        assert!(matches!(
            device_status(device_state(&roots.device)),
            DeviceHealthStatus::Unknown
        ));
        assert!(matches!(
            node(&roots, "app").problem,
            Some(SystemRuntimeHealthProblem::Missing)
        ));
        assert!(matches!(
            device_status(device_state(&empty.device)),
            DeviceHealthStatus::Unknown
        ));
        // Only the configured node and its inputs concern the device.
        assert!(configured.device.issues.is_empty());
        assert_eq!(issues(&missing), ["absent"]);
        assert_eq!(issues(&roots), ["app"]);
    }

    fn issues(report: &SystemRuntimeReport) -> Vec<&str> {
        report.device.issues.iter().map(|id| id.as_str()).collect()
    }

    /// New results with the same answers and other messages do not warrant a
    /// new report, while changed answers do.
    #[test]
    fn report_key_ignores_new_evidence_with_the_same_answers() {
        let root = device(&[(
            "usr/lib/system-runtime/health/nodes/check.json",
            json!({"id": "check"}),
        )]);
        let context = HealthContext::current().unwrap();
        let status = |healthy: &str, message: &str, observed_at_ms: u64| {
            json!({"id": "check", "usable": "Yes", "healthy": healthy, "bootId": context.boot_id,
                   "observedAtMs": observed_at_ms, "maxAgeMs": 600000, "message": message})
        };
        let path = "run/system-runtime/health/status/check.json";

        write(
            root.path(),
            path,
            status("Yes", "1 GB free", context.now_ms - 1),
        );
        let first = ReportKey::of(&evaluate(root.path(), None, Default::default()).unwrap());
        write(
            root.path(),
            path,
            status("Yes", "2 GB free", context.now_ms),
        );
        let second = ReportKey::of(&evaluate(root.path(), None, Default::default()).unwrap());
        write(root.path(), path, status("No", "2 GB free", context.now_ms));
        let third = ReportKey::of(&evaluate(root.path(), None, Default::default()).unwrap());

        assert_eq!(first, second);
        assert_ne!(second, third);
    }

    fn device(files: &[(&str, serde_json::Value)]) -> TempDir {
        let root = TempDir::new().unwrap();
        for (path, record) in files {
            write(root.path(), path, record.clone());
        }
        root
    }

    fn write(root: &Path, path: &str, record: serde_json::Value) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, record.to_string()).unwrap();
    }

    fn node<'report>(
        report: &'report SystemRuntimeReport,
        id: &str,
    ) -> &'report SystemRuntimeHealthNode {
        report
            .health_nodes
            .iter()
            .find(|node| node.id == id)
            .unwrap()
    }
}
