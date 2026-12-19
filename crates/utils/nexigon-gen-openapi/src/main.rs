//! Generate the OpenAPI document from the Hub action list and Sidex schemas.

use std::io::Write;

use nexigon_api::with_actions;
use sidex::types::Map;
use sidex_types_openapi as openapi;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut schemas = sidex::formats::json::from_str(include_str!("../schemas.json"))?;

    let mut paths = Map::new();
    macro_rules! add_action {
        ($(($name:literal, $variant:ident, $input:path, $output:path),)*) => {
            $(
                add_action(&mut paths, $name, stringify!($input), stringify!($output), &mut schemas)?;
            )*
        };
    }

    with_actions!(add_action);

    let components = openapi::Components::new()
        .with_schemas(Some(schemas))
        .with_responses(Some(action_error_components()));

    let openapi = openapi::OpenApi::new(
        "3.0.1".to_owned(),
        openapi::Info::new("Nexigon Hub API".to_owned(), "0.1.0".to_owned()).with_description(
            Some(openapi::Markdown::new(
                include_str!("../docs/description.md").to_owned(),
            )),
        ),
    )
    .with_components(Some(components))
    .with_paths(Some(openapi::Paths::new(paths)))
    .with_tags(Some(
        [
            ("actor", "Actor"),
            ("users", "Users"),
            ("organizations", "Organizations"),
            ("projects", "Projects"),
            ("devices", "Devices"),
            ("repositories", "Repositories"),
            ("instance", "Instance"),
            ("cluster", "Cluster"),
            ("audit", "Audit"),
            ("jobs", "Jobs"),
        ]
        .into_iter()
        .map(|(tag, name)| {
            openapi::Tag::new(tag.to_owned()).with_display_name(Some(name.to_owned()))
        })
        .collect(),
    ));
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, &openapi)?;
    stdout.flush()?;
    Ok(())
}

/// Use the input type's documentation as the description of its action.
fn add_action(
    paths: &mut Map<String, openapi::PathItem>,
    name: &str,
    input: &str,
    output: &str,
    schemas: &mut Map<String, openapi::schema::SchemaObject>,
) -> Result<(), String> {
    let (tag, summary) = name
        .rsplit_once('_')
        .ok_or_else(|| format!("missing tag in action {name}"))?;
    let input = schema_name(input);
    let output = schema_name(output);
    let input_schema = schemas
        .get_mut(&input)
        .ok_or_else(|| format!("missing input schema {input} for action {name}"))?;
    let docs = input_schema.metadata.description.take().unwrap_or_default();
    if !schemas.contains_key(&output) {
        return Err(format!("missing output schema {output} for action {name}"));
    }

    let body = openapi::RequestBody::new(json_content(&input));
    let operation = openapi::Operation::new()
        .with_operation_id(Some(name.to_owned()))
        .with_summary(Some(summary.to_owned()))
        .with_description(Some(openapi::Markdown::new(docs)))
        .with_request_body(Some(openapi::MaybeRef::Value(body)))
        .with_responses(Some(action_responses(&output)))
        .with_tags(Some(vec![tag.to_owned()]));
    let path = format!("/api/v1/actions/invoke/{name}");
    paths.insert(path, openapi::PathItem::new().with_post(Some(operation)));
    Ok(())
}

/// Convert the Rust path emitted by the action macro into a Sidex schema name.
fn schema_name(path: &str) -> String {
    let path = path
        .split("::")
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(".");
    format!("nexigon_api.{path}")
}

fn json_content(schema: &str) -> Map<String, openapi::MediaType> {
    let mut content = Map::new();
    let reference = schema_ref(format!("#/components/schemas/{schema}"));
    content.insert(
        "application/json".to_owned(),
        openapi::MediaType::new().with_schema(Some(reference)),
    );
    content
}

/// Document the same HTTP error responses for each action.
fn action_responses(output: &str) -> openapi::Responses {
    let mut responses = Map::new();
    let success = openapi::Response::new(openapi::Markdown::new(String::new()))
        .with_content(Some(json_content(output)));
    responses.insert("200".to_owned(), openapi::MaybeRef::Value(success));
    for error in ACTION_ERRORS {
        responses.insert(error.status.to_owned(), action_error_ref(error.name));
    }
    openapi::Responses::new(responses)
}

struct ActionErrorResponse {
    status: &'static str,
    name: &'static str,
    description: &'static str,
    retry_after: bool,
}

const ACTION_ERRORS: &[ActionErrorResponse] = &[
    ActionErrorResponse {
        status: "400",
        name: "InvalidAction",
        description: "The action input is invalid.",
        retry_after: false,
    },
    ActionErrorResponse {
        status: "403",
        name: "ForbiddenAction",
        description: "The actor is not allowed to invoke the action.",
        retry_after: false,
    },
    ActionErrorResponse {
        status: "429",
        name: "ActionRateLimited",
        description: "The actor or rate-limit capacity is exhausted.",
        retry_after: true,
    },
    ActionErrorResponse {
        status: "500",
        name: "InternalAction",
        description: "The action failed internally.",
        retry_after: false,
    },
    ActionErrorResponse {
        status: "503",
        name: "ActionUnavailable",
        description: "Global or dependency capacity is exhausted.",
        retry_after: true,
    },
];

fn action_error_components() -> Map<String, openapi::MaybeRef<openapi::Response>> {
    ACTION_ERRORS
        .iter()
        .map(|error| {
            (
                error.name.to_owned(),
                action_error_response(error.description, error.retry_after),
            )
        })
        .collect()
}

/// Reference a reusable action error response by component name.
fn action_error_ref(name: &str) -> openapi::MaybeRef<openapi::Response> {
    openapi::MaybeRef::Reference(openapi::Reference::new(format!(
        "#/components/responses/{name}"
    )))
}

/// Build an action error response with structured JSON and optional retry metadata.
fn action_error_response(
    description: &str,
    retry_after: bool,
) -> openapi::MaybeRef<openapi::Response> {
    let response = openapi::Response::new(openapi::Markdown::new(description.to_owned()))
        .with_content(Some(json_content("nexigon_api.errors.ActionError")));
    let response = if retry_after {
        let schema = openapi::schema::SchemaObject::new().with_allowed_types(Some(
            openapi::schema::MaybeArray::Single(openapi::schema::Type::Integer),
        ));
        let header = openapi::Header::new()
            .with_description(Some(openapi::Markdown::new(
                "Seconds to wait before retrying.".to_owned(),
            )))
            .with_required(Some(true))
            .with_schema(Some(schema));
        let mut headers = Map::new();
        headers.insert("Retry-After".to_owned(), openapi::MaybeRef::Value(header));
        response.with_headers(Some(headers))
    } else {
        response
    };
    openapi::MaybeRef::Value(response)
}

/// Create a JSON Schema for a reference to another schema.
fn schema_ref(path: impl Into<String>) -> openapi::schema::SchemaObject {
    openapi::schema::SchemaObject::new()
        .with_reference(Some(openapi::schema::SchemaRef::new(path.into())))
}
