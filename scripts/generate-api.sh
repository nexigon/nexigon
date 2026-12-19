#!/usr/bin/env bash
set -euo pipefail

repository_root="$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd -- "$repository_root"

mode="${1:-}"
if [[ $# -gt 1 || ( $# -eq 1 && "$mode" != "--check" ) ]]; then
    echo "Usage: $0 [--check]" >&2
    exit 2
fi

generated_directory="$(mktemp -d)"
trap 'rm -rf -- "$generated_directory"' EXIT

generate_schema() {
    local crate="$1"
    local output="$2"
    (
        cd -- "$crate"
        sidex generate json-schema "$output"
    )
}

publish_artifact() {
    local source="$1"
    local destination="$2"
    if [[ "$mode" == "--check" ]]; then
        if ! cmp -s -- "$source" "$destination"; then
            echo "$destination is stale or missing. Run 'mise run generate'." >&2
            exit 1
        fi
    else
        mv -- "$source" "$destination"
    fi
}

generate_schema crates/libs/nexigon-api "$generated_directory/api"
generate_schema crates/apps/nexigon-cli "$generated_directory/cli"
generate_schema crates/apps/nexigon-agent "$generated_directory/agent"

# Check the schema inputs before compiling the generator, which embeds schemas.json.
publish_artifact "$generated_directory/api/schema-defs.json" crates/utils/nexigon-gen-openapi/schemas.json
publish_artifact "$generated_directory/cli/nexigon_cli.config.Config.schema.json" schemas/nexigon-cli.schema.json
publish_artifact "$generated_directory/agent/nexigon_agent.config.Config.schema.json" schemas/nexigon-agent.schema.json

cargo run --locked --bin nexigon-gen-openapi > "$generated_directory/openapi.json"
publish_artifact "$generated_directory/openapi.json" api/openapi.json
if [[ "$mode" != "--check" ]]; then
    bash scripts/fmt.sh
fi
