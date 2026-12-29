#!/usr/bin/env bash
# In a disposable checkout of 6626b808c copy this script and the two new
# test files (crates/rg-ci/src/actions/tests/baseline.rs and
# crates/rg-http/src/api/runners/action_baseline.rs) at their original paths.
# Run bash scripts/action-baseline.sh and compare crates/rg-ci/src/actions_*_6626b808c.json.
set -euo pipefail
ci=crates/rg-ci/src/actions.rs
http=crates/rg-http/src/api/runners.rs
[[ ! -e crates/rg-ci/src/actions_baseline_6626b808c.json ]]
sed -i '/^mod tests {$/a\    mod baseline;' "$ci"
printf '\n#[cfg(test)]\nmod action_baseline;\n' >> "$http"
# The old WorkflowContext and PipelineGraph predate event payloads.
sed -i '/event_payload: None,/d' crates/rg-ci/src/actions/tests/baseline.rs
export WRITE_ACTION_BASELINE=1
cargo test -p rg-ci --lib -j 6 -- expansion_without_continue_on_error_matches_6626b808c_baseline
test -s crates/rg-ci/src/actions_baseline_6626b808c.json
cargo test -p rg-http --lib -j 6 -- action_baseline_protocols_match_6626b808c
test -s crates/rg-ci/src/actions_protocols_6626b808c.json
