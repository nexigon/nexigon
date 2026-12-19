//! Compile command schemas and bound the work of validating inputs, outputs and stream
//! items.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use anyhow::Context;

pub(crate) const MAX_COMMAND_SCHEMA_BYTES: usize = 64 * 1024;
const MAX_COMMAND_EXPANDED_SCHEMA_BYTES: usize = 512 * 1024;
const MAX_COMMAND_SCHEMA_DEPTH: usize = 32;
const MAX_COMMAND_SCHEMA_NODES: usize = 4096;
pub(crate) const MAX_COMMAND_SCHEMA_WORK: usize = 256;
const MAX_COMMAND_SCHEMA_PATTERN_BYTES: usize = 1024;
const MAX_COMMAND_INSTANCE_DEPTH: usize = 64;
pub(crate) const MAX_COMMAND_INSTANCE_NODES: usize = 1024;
const MAX_COMMAND_INSTANCE_SCALAR_BYTES: usize = 64 * 1024;
const MAX_COMMAND_VALIDATION_WORK_BYTES: usize = 16 * 1024 * 1024;

pub(crate) struct CompiledCommandSchema {
    pub(crate) value: serde_json::Value,
    validator: Arc<jsonschema::JSONSchema>,
    validation_work: usize,
    pub(crate) expanded_bytes: usize,
}

impl CompiledCommandSchema {
    pub(crate) fn compile(
        schema: Option<&str>,
        kind: &str,
        path: &Path,
    ) -> anyhow::Result<Option<Self>> {
        let Some(schema) = schema else {
            return Ok(None);
        };
        if schema.len() > MAX_COMMAND_SCHEMA_BYTES {
            anyhow::bail!(
                "{kind} schema in {} exceeds the {MAX_COMMAND_SCHEMA_BYTES} byte limit",
                path.display()
            );
        }
        let value: serde_json::Value = serde_json::from_str(schema)
            .with_context(|| format!("invalid {kind} schema JSON in {}", path.display()))?;
        let mut nodes = 0usize;
        validate_schema_shape(&value, 0, &mut nodes)
            .with_context(|| format!("invalid {kind} schema in {}", path.display()))?;
        let (expanded, validation_work) = expand_schema_references(&value)
            .with_context(|| format!("invalid {kind} schema in {}", path.display()))?;
        let expanded_bytes = serde_json::to_vec(&expanded)
            .with_context(|| {
                format!(
                    "failed to serialize expanded {kind} schema in {}",
                    path.display()
                )
            })?
            .len();
        if expanded_bytes > MAX_COMMAND_EXPANDED_SCHEMA_BYTES {
            anyhow::bail!(
                "expanded {kind} schema in {} exceeds the {MAX_COMMAND_EXPANDED_SCHEMA_BYTES} serialized byte limit",
                path.display()
            );
        }
        let validator = jsonschema::JSONSchema::options()
            .with_draft(jsonschema::Draft::Draft7)
            .compile(&expanded)
            .map_err(|error| {
                anyhow::anyhow!(
                    "failed to compile {kind} schema in {}: {error}",
                    path.display()
                )
            })?;
        Ok(Some(Self {
            value,
            validator: Arc::new(validator),
            validation_work,
            expanded_bytes,
        }))
    }

    pub(crate) async fn validate(&self, value: &serde_json::Value) -> anyhow::Result<()> {
        let instance_work = validate_command_instance(value)?;
        let validation_work = self
            .validation_work
            .checked_mul(instance_work)
            .context("schema validation work overflow")?;
        if validation_work > MAX_COMMAND_VALIDATION_WORK_BYTES {
            anyhow::bail!(
                "schema validation exceeds the {MAX_COMMAND_VALIDATION_WORK_BYTES} work budget"
            );
        }
        let validator = Arc::clone(&self.validator);
        let value = value.clone();
        let valid = tokio::task::spawn_blocking(move || validator.is_valid(&value))
            .await
            .context("schema validation worker failed")?;
        if valid {
            Ok(())
        } else {
            anyhow::bail!("schema validation failed")
        }
    }
}

fn validate_schema_shape(
    value: &serde_json::Value,
    depth: usize,
    nodes: &mut usize,
) -> anyhow::Result<()> {
    if depth > MAX_COMMAND_SCHEMA_DEPTH {
        anyhow::bail!("schema exceeds the maximum nesting depth");
    }
    *nodes = nodes.checked_add(1).context("schema node count overflow")?;
    if *nodes > MAX_COMMAND_SCHEMA_NODES {
        anyhow::bail!("schema exceeds the maximum node count");
    }
    match value {
        serde_json::Value::Object(object) => {
            // jsonschema 0.18's resolver discovers `$id` while walking raw JSON
            // pointers, including through annotation/literal objects. Reject it
            // everywhere so a reference cannot silently change resolution scope.
            if object.contains_key("$id") {
                anyhow::bail!("schema $id scopes are not allowed");
            }
            for child in object.values() {
                validate_schema_shape(child, depth + 1, nodes)?;
            }
        }
        serde_json::Value::Array(array) => {
            for child in array {
                validate_schema_shape(child, depth + 1, nodes)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_schema_node_policy(
    object: &serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<usize> {
    let mut work = 1usize;
    if let Some(dialect) = object.get("$schema") {
        let dialect = dialect
            .as_str()
            .context("schema $schema must be a string")?;
        if !matches!(
            dialect,
            "http://json-schema.org/draft-07/schema#" | "https://json-schema.org/draft-07/schema"
        ) {
            anyhow::bail!("only JSON Schema Draft 7 is supported");
        }
    }
    if let Some(reference) = object.get("$ref") {
        reference.as_str().context("schema $ref must be a string")?;
        return Ok(work);
    }
    if let Some(pattern) = object.get("pattern") {
        validate_linear_pattern(pattern, "pattern")?;
        work = work
            .checked_add(pattern.as_str().expect("validated string").len())
            .context("schema work count overflow")?;
    }
    if let Some(patterns) = object.get("patternProperties") {
        let patterns = patterns
            .as_object()
            .context("schema patternProperties must be an object")?;
        for pattern in patterns.keys() {
            validate_linear_pattern_str(pattern, "patternProperties")?;
            work = work
                .checked_add(pattern.len())
                .context("schema work count overflow")?;
        }
    }
    if let Some(format) = object.get("format") {
        let format = format.as_str().context("schema format must be a string")?;
        if format == "regex" {
            anyhow::bail!("schema format \"regex\" is not allowed");
        }
    }
    Ok(work)
}

/// Inline supported local references before compiling a single Draft 7 schema.
/// Keep the original for publication. Expansion avoids lazy reference compilation
/// in jsonschema 0.18 and bounds the cost of repeated references before validation.
fn expand_schema_references(
    root: &serde_json::Value,
) -> anyhow::Result<(serde_json::Value, usize)> {
    fn reference_pointer(reference: &str) -> anyhow::Result<&str> {
        if reference == "#" {
            return Ok("");
        }
        if reference.contains('%') {
            anyhow::bail!("percent-encoded schema references are not allowed");
        }
        reference
            .strip_prefix('#')
            .filter(|pointer| pointer.starts_with('/'))
            .context(
                "schema references must be local JSON pointers; external references and anchors are not allowed",
            )
    }

    fn add_work(work: &mut usize, amount: usize) -> anyhow::Result<()> {
        *work = work
            .checked_add(amount)
            .context("schema work count overflow")?;
        if *work > MAX_COMMAND_SCHEMA_WORK {
            anyhow::bail!(
                "expanded schema exceeds the {MAX_COMMAND_SCHEMA_WORK} validation-work limit"
            );
        }
        Ok(())
    }

    fn expand(
        root: &serde_json::Value,
        value: &serde_json::Value,
        active: &mut HashSet<String>,
        work: &mut usize,
    ) -> anyhow::Result<serde_json::Value> {
        match value {
            serde_json::Value::Object(object) => {
                add_work(work, validate_schema_node_policy(object)?)?;
                if let Some(reference) = object.get("$ref") {
                    let reference = reference.as_str().context("schema $ref must be a string")?;
                    let pointer = reference_pointer(reference)?;
                    if !active.insert(pointer.to_owned()) {
                        anyhow::bail!("recursive schema reference {reference:?} is not allowed");
                    }
                    let target = root.pointer(pointer).with_context(|| {
                        format!("schema reference {reference:?} does not exist")
                    })?;
                    let expanded = expand(root, target, active, work)?;
                    active.remove(pointer);
                    return Ok(expanded);
                }

                let mut expanded = object.clone();
                for keyword in [
                    "additionalItems",
                    "additionalProperties",
                    "contains",
                    "else",
                    "if",
                    "not",
                    "propertyNames",
                    "then",
                ] {
                    if let Some(child) = object.get(keyword) {
                        expanded.insert(keyword.to_owned(), expand(root, child, active, work)?);
                    }
                }

                if let Some(items) = object.get("items") {
                    let items = if let Some(items) = items.as_array() {
                        serde_json::Value::Array(
                            items
                                .iter()
                                .map(|item| expand(root, item, active, work))
                                .collect::<anyhow::Result<Vec<_>>>()?,
                        )
                    } else {
                        expand(root, items, active, work)?
                    };
                    expanded.insert("items".to_owned(), items);
                }

                for keyword in ["allOf", "anyOf", "oneOf"] {
                    if let Some(children) = object.get(keyword) {
                        let children = children
                            .as_array()
                            .with_context(|| format!("schema {keyword} must be an array"))?;
                        expanded.insert(
                            keyword.to_owned(),
                            serde_json::Value::Array(
                                children
                                    .iter()
                                    .map(|child| expand(root, child, active, work))
                                    .collect::<anyhow::Result<Vec<_>>>()?,
                            ),
                        );
                    }
                }

                for keyword in ["$defs", "definitions", "patternProperties", "properties"] {
                    if let Some(children) = object.get(keyword) {
                        let children = children
                            .as_object()
                            .with_context(|| format!("schema {keyword} must be an object"))?;
                        let mut expanded_children = children.clone();
                        for (name, child) in children {
                            expanded_children
                                .insert(name.clone(), expand(root, child, active, work)?);
                        }
                        expanded.insert(
                            keyword.to_owned(),
                            serde_json::Value::Object(expanded_children),
                        );
                    }
                }

                if let Some(dependencies) = object.get("dependencies") {
                    let dependencies = dependencies
                        .as_object()
                        .context("schema dependencies must be an object")?;
                    let mut expanded_dependencies = dependencies.clone();
                    for (name, dependency) in dependencies {
                        if !dependency.is_array() {
                            expanded_dependencies
                                .insert(name.clone(), expand(root, dependency, active, work)?);
                        }
                    }
                    expanded.insert(
                        "dependencies".to_owned(),
                        serde_json::Value::Object(expanded_dependencies),
                    );
                }
                Ok(serde_json::Value::Object(expanded))
            }
            serde_json::Value::Bool(_) => {
                add_work(work, 1)?;
                Ok(value.clone())
            }
            _ => anyhow::bail!("schema nodes must be objects or booleans"),
        }
    }

    let mut work = 0;
    let expanded = expand(root, root, &mut HashSet::new(), &mut work)?;
    Ok((expanded, work))
}

fn validate_linear_pattern(value: &serde_json::Value, keyword: &str) -> anyhow::Result<()> {
    let pattern = value
        .as_str()
        .with_context(|| format!("schema {keyword} must be a string"))?;
    validate_linear_pattern_str(pattern, keyword)
}

fn validate_linear_pattern_str(pattern: &str, keyword: &str) -> anyhow::Result<()> {
    if pattern.len() > MAX_COMMAND_SCHEMA_PATTERN_BYTES {
        anyhow::bail!(
            "schema {keyword} exceeds the {MAX_COMMAND_SCHEMA_PATTERN_BYTES} byte pattern limit"
        );
    }
    regex::Regex::new(pattern)
        .with_context(|| format!("unsupported {keyword} regex {pattern:?}"))?;
    Ok(())
}

fn validate_command_instance(value: &serde_json::Value) -> anyhow::Result<usize> {
    fn visit(
        value: &serde_json::Value,
        depth: usize,
        nodes: &mut usize,
        scalar_bytes: &mut usize,
    ) -> anyhow::Result<()> {
        if depth > MAX_COMMAND_INSTANCE_DEPTH {
            anyhow::bail!("value exceeds the maximum nesting depth");
        }
        *nodes = nodes
            .checked_add(1)
            .context("command value node count overflow")?;
        if *nodes > MAX_COMMAND_INSTANCE_NODES {
            anyhow::bail!("value exceeds the maximum node count");
        }
        match value {
            serde_json::Value::Array(array) => {
                for child in array {
                    visit(child, depth + 1, nodes, scalar_bytes)?;
                }
            }
            serde_json::Value::Object(object) => {
                for (key, child) in object {
                    *scalar_bytes = scalar_bytes
                        .checked_add(key.len())
                        .context("command value byte count overflow")?;
                    visit(child, depth + 1, nodes, scalar_bytes)?;
                }
            }
            serde_json::Value::String(string) => {
                *scalar_bytes = scalar_bytes
                    .checked_add(string.len())
                    .context("command value byte count overflow")?;
            }
            serde_json::Value::Number(number) => {
                *scalar_bytes = scalar_bytes
                    .checked_add(number.to_string().len())
                    .context("command value byte count overflow")?;
            }
            serde_json::Value::Bool(_) => *scalar_bytes += 1,
            serde_json::Value::Null => {}
        }
        if *scalar_bytes > MAX_COMMAND_INSTANCE_SCALAR_BYTES {
            anyhow::bail!(
                "value exceeds the {MAX_COMMAND_INSTANCE_SCALAR_BYTES} scalar-byte limit"
            );
        }
        Ok(())
    }

    let mut nodes = 0;
    let mut scalar_bytes = 0;
    visit(value, 0, &mut nodes, &mut scalar_bytes)?;
    scalar_bytes
        .checked_add(
            nodes
                .checked_mul(64)
                .context("command value structural work overflow")?,
        )
        .context("command value work overflow")
}
