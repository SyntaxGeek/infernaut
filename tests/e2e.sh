#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

cargo build --quiet --bins
rm -rf target/sniffer-e2e-output

python3 tests/mock_provider.py &
mock_pid=$!
python3 tests/mock_provider.py 18082 &
mock2_pid=$!
cp tests/e2e.toml target/e2e-live.toml
INFERNAUT_API_KEY=e2e-secret \
  E2E_HERMES_KEY=hermes-e2e-secret \
  cargo run --quiet -- target/e2e-live.toml &
router_pid=$!
cloud_router_pid=""
throwaway_pid=""
trap 'kill "$router_pid" ${cloud_router_pid:-} "$throwaway_pid" "$mock_pid" "$mock2_pid" 2>/dev/null || true' EXIT

for _ in {1..50}; do
  if curl --silent --fail --max-time 1 http://127.0.0.1:14040/health >/dev/null; then
    break
  fi
  sleep 0.1
done

[[ "$(curl --silent --head --output /dev/null --write-out '%{http_code}' \
  http://127.0.0.1:14040/api/hello)" == "200" ]]
[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' \
  http://127.0.0.1:14040/api/hello)" == "401" ]]

INFERNAUT_API_KEY=e2e-secret \
  target/debug/infernaut config validate tests/e2e.toml >/dev/null
doctor=$(INFERNAUT_API_KEY=e2e-secret \
  target/debug/infernaut config doctor tests/e2e.toml --json)
[[ "$(jq -r '.providers[] | select(.id == "mock") | .available' <<<"$doctor")" == "true" ]]
[[ "$(jq '[.models[] | select(.state == "unclassified")] | length' <<<"$doctor")" -ge 1 ]]
routing_explanation=$(INFERNAUT_API_KEY=e2e-secret \
  target/debug/infernaut routing explain route/private/auto \
  --prompt "Architect and implement a new authentication component across the codebase." \
  --config tests/e2e.toml)
[[ "$(jq -r '.classification.task' <<<"$routing_explanation")" == "code" ]]
[[ "$(jq -r '.selected_model' <<<"$routing_explanation")" == "mock/org/beta" ]]

INFERNAUT_API_KEY=e2e-secret \
  OPENAI_E2E_API_KEY=openai-e2e-secret \
  XAI_E2E_API_KEY=xai-e2e-secret \
  OLLAMA_E2E_API_KEY=ollama-e2e-secret \
  target/debug/infernaut tests/cloud-e2e.toml &
cloud_router_pid=$!
for _ in {1..50}; do
  if curl --silent --fail --max-time 1 http://127.0.0.1:14041/health >/dev/null; then
    break
  fi
  sleep 0.1
done

cloud_models=$(curl --silent --fail http://127.0.0.1:14041/v1/models \
  -H 'Authorization: Bearer e2e-secret')
[[ "$cloud_models" == *'"id":"openai/alpha"'* ]]
[[ "$cloud_models" != *'"id":"openai/org/beta"'* ]]
[[ "$cloud_models" == *'"id":"xai/grok-4.3"'* ]]
[[ "$cloud_models" == *'"id":"xai/grok-latest"'* ]]
[[ "$cloud_models" == *'"id":"ollama-cloud/ollama-cloud-model"'* ]]
[[ "$cloud_models" == *'"id":"route/cloud"'* ]]

openai_response=$(curl --silent --fail \
  http://127.0.0.1:14041/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"openai/alpha","messages":[{"role":"user","content":"hello"}]}')
[[ "$openai_response" == *'"model":"alpha"'* ]]

xai_response=$(curl --silent --fail \
  http://127.0.0.1:14041/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"xai/grok-latest","messages":[{"role":"user","content":"hello"}]}')
[[ "$xai_response" == *'"model":"grok-latest"'* ]]

ollama_response=$(curl --silent --fail \
  http://127.0.0.1:14041/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"ollama-cloud/ollama-cloud-model","messages":[{"role":"user","content":"hello"}]}')
[[ "$ollama_response" == *'"model":"ollama-cloud-model"'* ]]

unsupported_messages=$(curl --silent \
  --write-out $'\n%{http_code}' \
  http://127.0.0.1:14041/v1/messages \
  -H 'x-api-key: e2e-secret' \
  -H 'anthropic-version: 2023-06-01' \
  -H 'Content-Type: application/json' \
  --data '{"model":"openai/alpha","max_tokens":16,"messages":[{"role":"user","content":"hello"}]}')
unsupported_messages_status="${unsupported_messages##*$'\n'}"
unsupported_messages_body="${unsupported_messages%$'\n'*}"
[[ "$unsupported_messages_status" == "400" ]]
[[ "$unsupported_messages_body" == *'"type":"error"'* ]]
[[ "$unsupported_messages_body" == *'"code":"unsupported_endpoint"'* ]]

privacy_status=$(curl --silent --output /dev/null --write-out '%{http_code}' \
  http://127.0.0.1:14041/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'x-infernaut-privacy: local_only' \
  -H 'Content-Type: application/json' \
  --data '{"model":"openai/alpha","messages":[{"role":"user","content":"private"}]}')
[[ "$privacy_status" == "403" ]]

# A provider redirect must be rejected, never replaying the private body.
redirect_status=$(curl --silent --output /dev/null --write-out '%{http_code}' \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'x-infernaut-privacy: local_only' \
  -H 'Content-Type: application/json' \
  --data '{"model":"mock/org/beta","messages":[{"role":"user","content":"redirect-test"}]}')
[[ "$redirect_status" == "502" ]]

models=$(curl --silent --fail http://127.0.0.1:14040/v1/models \
  -H 'Authorization: Bearer e2e-secret')
[[ "$models" == *'"id":"mock/alpha"'* ]]
[[ "$models" == *'"id":"mock/compressor"'* ]]
[[ "$models" == *'"id":"mock/org/beta"'* ]]
[[ "$models" == *'"id":"llamacpp/llama-alpha"'* ]]
[[ "$models" == *'"id":"llamacpp/org/llama-beta"'* ]]
[[ "$(jq -r '.data[] | select(.id == "vllm/vllm-only") | .max_input_tokens' <<<"$models")" == "262144" ]]
[[ "$(jq -r '.data[] | select(.id == "route/vllm-test") | .max_input_tokens' <<<"$models")" == "262144" ]]
[[ "$(jq -r '.data[] | select(.id == "route/private/auto") | .max_input_tokens' <<<"$models")" == "32000" ]]
[[ "$models" == *'"id":"route/private"'* ]]
[[ "$models" == *'"id":"route/private/auto"'* ]]
[[ "$models" == *'"id":"pool/chat"'* ]]
[[ "$models" == *'"id":"alias/chat"'* ]]
[[ "$(jq -r '.data[] | select(.id == "pool/chat") | .["x-infernaut"].kind' <<<"$models")" == "pool" ]]
[[ "$(jq '.data[] | select(.id == "pool/chat") | .["x-infernaut"].members | length' <<<"$models")" == "2" ]]
[[ "$models" != *'forbidden-cloud'* ]]
[[ "$models" != *'nemotron-parakeet'* ]]
[[ "$models" != *'tts-1'* ]]
[[ "$models" != *'private/transcription'* ]]
[[ "$models" != *'private/speech'* ]]

transcription=$(curl --silent --fail \
  http://127.0.0.1:14040/v1/audio/transcriptions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'x-infernaut-privacy: local_only' \
  -F 'file=@/dev/null;filename=sample.wav;type=audio/wav' \
  -F 'model=route/private/transcription')
[[ "$(jq -r '.text' <<<"$transcription")" == "mock transcription" ]]

voices=$(curl --silent --fail \
  http://127.0.0.1:14040/v1/audio/voices \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'x-infernaut-privacy: local_only')
[[ "$(jq -r '.data[0].id' <<<"$voices")" == "tara" ]]

speech_wav=$(mktemp)
curl --silent --fail \
  http://127.0.0.1:14040/v1/audio/speech \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'x-infernaut-privacy: local_only' \
  -H 'Content-Type: application/json' \
  --data '{"model":"route/private/speech","input":"Hello from the e2e suite.","voice":"tara"}' \
  --output "$speech_wav"
grep -a -q '^RIFFMOCKWAVE$' "$speech_wav"

speech_stream_wav=$(mktemp)
curl --silent --fail \
  http://127.0.0.1:14040/v1/audio/speech/stream \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'x-infernaut-privacy: local_only' \
  -H 'Content-Type: application/json' \
  --data '{"model":"route/private/speech","input":"Stream this.","voice":"tara"}' \
  --output "$speech_stream_wav"
grep -a -q '^RIFFMOCKWAVE$' "$speech_stream_wav"

anthropic_model=$(curl --silent --fail \
  http://127.0.0.1:14040/v1/models/route/vllm-test \
  -H 'x-api-key: e2e-secret' \
  -H 'anthropic-version: 2023-06-01')
[[ "$(jq -r '.max_input_tokens' <<<"$anthropic_model")" == "262144" ]]
[[ "$(jq -r '.display_name' <<<"$anthropic_model")" == "vLLM Test" ]]
[[ "$(jq -r '.type' <<<"$anthropic_model")" == "model" ]]

anthropic_response=$(curl --silent --fail \
  http://127.0.0.1:14040/v1/messages \
  -H 'x-api-key: e2e-secret' \
  -H 'anthropic-version: 2023-06-01' \
  -H 'Content-Type: application/json' \
  --data '{"model":"route/private","system":"Keep replies short.","max_tokens":16,"messages":[{"role":"user","content":"hello"}]}')
[[ "$anthropic_response" == *'"type":"message"'* ]]
[[ "$anthropic_response" == *'"model":"alpha-loaded"'* ]]
[[ "$anthropic_response" == *'"type":"text","text":"ok"'* ]]

anthropic_count_headers=$(mktemp)
anthropic_count=$(curl --silent --fail --dump-header "$anthropic_count_headers" \
  http://127.0.0.1:14040/v1/messages/count_tokens \
  -H 'x-api-key: e2e-secret' \
  -H 'anthropic-version: 2023-06-01' \
  -H 'Content-Type: application/json' \
  --data '{"model":"route/private","system":"Keep replies short.","messages":[{"role":"user","content":"hello"}]}')
[[ "$(jq -r '.input_tokens' <<<"$anthropic_count")" -gt 0 ]]
tr -d '\r' < "$anthropic_count_headers" | grep -q '^x-infernaut-resolved-model: mock/alpha$'

anthropic_stream=$(curl --silent --fail \
  http://127.0.0.1:14040/v1/messages \
  -H 'x-api-key: e2e-secret' \
  -H 'anthropic-version: 2023-06-01' \
  -H 'Content-Type: application/json' \
  --data '{"model":"route/private","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"hello"}]}')
[[ "$anthropic_stream" == *'event: message_start'* ]]
[[ "$anthropic_stream" == *'"model": "alpha-loaded"'* ]]
[[ "$anthropic_stream" == *'event: message_stop'* ]]

headers=$(mktemp)
response=$(curl --silent --fail --dump-header "$headers" \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"route/private","messages":[{"role":"user","content":"hello"}]}')

[[ "$response" == *'"model":"alpha-loaded"'* ]]
tr -d '\r' < "$headers" | grep -q '^x-infernaut-requested-model: route/private$'
tr -d '\r' < "$headers" | grep -q '^x-infernaut-resolved-model: mock/alpha$'
tr -d '\r' < "$headers" | grep -q '^x-infernaut-request-id: inf_'

light_routed=$(curl --silent --fail \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"route/private/auto","messages":[{"role":"user","content":"Read src/config.rs and explain what the validate function does."}]}')
[[ "$light_routed" == *'"model":"alpha-loaded"'* ]]

compression_direct=$(curl --silent --fail \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"mock/compressor","messages":[{"role":"user","content":"compress this"}]}')
[[ "$compression_direct" == *'"model":"compression-loaded"'* ]]

heavy_routed=$(curl --silent --fail \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"route/private/auto","messages":[{"role":"user","content":"Architect and implement a new authentication component across the codebase with integration tests and concurrency controls."}]}')
[[ "$heavy_routed" == *'"model":"org/beta"'* ]]

named_client_response=$(curl --silent --fail \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer hermes-e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"route/private/auto","messages":[{"role":"user","content":"hello"}]}')
[[ "$named_client_response" == *'"model":"alpha-loaded"'* ]]
named_client_models=$(curl --silent --fail \
  http://127.0.0.1:14040/v1/models \
  -H 'Authorization: Bearer hermes-e2e-secret')
[[ "$named_client_models" == *'"id":"mock/alpha"'* ]]
[[ "$named_client_models" == *'"id":"recipe/hermes-private/primary"'* ]]
[[ "$named_client_models" != *'recipe/hermes-private/compression'* ]]
[[ "$named_client_models" != *'recipe/hermes-private/delegation'* ]]
[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer hermes-e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"recipe/hermes-private/compression","messages":[{"role":"user","content":"hello"}]}')" == "403" ]]
[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer hermes-e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"recipe/hermes-private/delegation","messages":[{"role":"user","content":"hello"}]}')" == "403" ]]
hermes_recipe_response=$(curl --silent --fail \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer hermes-e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"recipe/hermes-private/primary","messages":[{"role":"user","content":"hello"}]}')
[[ "$hermes_recipe_response" == *'"model":"alpha-loaded"'* ]]
hermes_delegation_response=$(curl --silent --fail \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer hermes-e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"recipe/hermes-private/primary","messages":[{"role":"system","content":"You are a focused subagent working on a specific delegated task.\n\nYOUR TASK:\nInspect the router.\n\nComplete this task using the tools available to you. Your response is returned to the parent agent as a summary."},{"role":"user","content":"Inspect the router."}]}')
[[ "$hermes_delegation_response" == *'"model":"org/beta"'* ]]
hermes_compression_response=$(curl --silent --fail \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer hermes-e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"recipe/hermes-private/primary","messages":[{"role":"user","content":"You are a summarization agent creating a context checkpoint. Produce only the structured summary.\nTURNS TO SUMMARIZE:\n[history]\nUse this exact structure:\n## Historical Task Snapshot"}]}')
[[ "$hermes_compression_response" == *'"model":"compression-loaded"'* ]]
[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' \
  http://127.0.0.1:14040/infernaut/v1/metrics \
  -H 'Authorization: Bearer hermes-e2e-secret')" == "403" ]]

# pools: affinity pinning, round-robin spread, alias targeting, fail-closed membership
pool_headers_one=$(mktemp)
pool_headers_two=$(mktemp)
curl --silent --fail --dump-header "$pool_headers_one" \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"pool/chat","messages":[{"role":"user","content":"pool affinity probe"}]}' >/dev/null
curl --silent --fail --dump-header "$pool_headers_two" \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"pool/chat","messages":[{"role":"user","content":"pool affinity probe"}]}' >/dev/null
tr -d '\r' < "$pool_headers_one" | grep -q '^x-infernaut-pool: pool/chat$'
pool_provider_one=$(tr -d '\r' < "$pool_headers_one" | sed -n 's/^x-infernaut-provider: //p')
pool_provider_two=$(tr -d '\r' < "$pool_headers_two" | sed -n 's/^x-infernaut-provider: //p')
[[ -n "$pool_provider_one" ]]
[[ "$pool_provider_one" == "$pool_provider_two" ]]

alias_pool_headers=$(mktemp)
curl --silent --fail --dump-header "$alias_pool_headers" \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"alias/chat","messages":[{"role":"user","content":"pool affinity probe"}]}' >/dev/null
tr -d '\r' < "$alias_pool_headers" | grep -q '^x-infernaut-pool: pool/chat$'
tr -d '\r' < "$alias_pool_headers" | grep -q "^x-infernaut-provider: $pool_provider_one$"

tiered_headers=$(mktemp)
curl --silent --fail --dump-header "$tiered_headers" \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"alias/tiered","messages":[{"role":"user","content":"pool contract probe"}]}' >/dev/null
tr -d '\r' < "$tiered_headers" | grep -q '^x-infernaut-pool: pool/tiered$'
tr -d '\r' < "$tiered_headers" | grep -q '^x-infernaut-resolved-model: mock/org/beta$'

oversized_code=$(curl --silent --output /dev/null --write-out '%{http_code}' \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"alias/oversized","messages":[{"role":"user","content":"pool contract probe"}]}')
[[ "$oversized_code" == "503" ]]
oversized_body=$(curl --silent \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"alias/oversized","messages":[{"role":"user","content":"pool contract probe"}]}')
[[ "$oversized_body" == *pool_no_eligible_member* ]]

alias_pool_plan=$(curl --silent --fail \
  http://127.0.0.1:14040/infernaut/v1/probes/plan \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"alias/chat"}')
[[ "$(jq -r '.resolved_model' <<<"$alias_pool_plan")" == "mock/alpha" ]]

spin_headers_one=$(mktemp)
spin_headers_two=$(mktemp)
curl --silent --fail --dump-header "$spin_headers_one" \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"pool/spin","messages":[{"role":"user","content":"spin request"}]}' >/dev/null
curl --silent --fail --dump-header "$spin_headers_two" \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"pool/spin","messages":[{"role":"user","content":"spin request"}]}' >/dev/null
tr -d '\r' < "$spin_headers_one" | grep -q '^x-infernaut-pool: pool/spin$'
spin_provider_one=$(tr -d '\r' < "$spin_headers_one" | sed -n 's/^x-infernaut-provider: //p')
spin_provider_two=$(tr -d '\r' < "$spin_headers_two" | sed -n 's/^x-infernaut-provider: //p')
[[ "$spin_provider_one" != "$spin_provider_two" ]]

[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"pool/ghost","messages":[{"role":"user","content":"hello"}]}')" == "503" ]]
ghost_body=$(curl --silent \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"pool/ghost","messages":[{"role":"user","content":"hello"}]}')
[[ "$ghost_body" == *pool_no_eligible_member* ]]

[[ "$(curl --silent --output /dev/null --write-out '%{http_code}' \
  http://127.0.0.1:14040/infernaut/v1/events)" == "401" ]]
telemetry_events=$(curl --silent --max-time 1 \
  http://127.0.0.1:14040/infernaut/v1/events \
  -H 'Authorization: Bearer e2e-secret' || true)
[[ "$telemetry_events" == *'"stage":"accepted"'* ]]
[[ "$telemetry_events" == *'"stage":"classified"'* ]]
[[ "$telemetry_events" == *'"stage":"completed"'* ]]
[[ "$telemetry_events" == *'"requested_model":"route/private/auto"'* ]]
[[ "$telemetry_events" == *'"pool":"pool/chat"'* ]]
[[ "$telemetry_events" == *'"resolved_model":"mock/org/beta"'* ]]
[[ "$telemetry_events" == *'"label":"Hermes Telegram","source":"client_key"'* ]]
[[ "$telemetry_events" != *'Architect and implement'* ]]

tool_loop_routed=$(curl --silent --fail \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"route/private/auto","messages":[{"role":"user","content":"Read src/config.rs and explain what the validate function does."},{"role":"assistant","content":null,"tool_calls":[{"id":"call_read","type":"function","function":{"name":"read_file","arguments":"{}"}}]},{"role":"tool","tool_call_id":"call_read","content":"Architect a new system component across multiple files."}]}')
[[ "$tool_loop_routed" == *'"model":"alpha-loaded"'* ]]

plugin_health=$(curl --silent --fail http://127.0.0.1:14040/health)
[[ "$(jq -r '.plugins.sniffer.running' <<<"$plugin_health")" == "true" ]]
[[ "$(jq -r '.plugins.sniffer.dropped_events' <<<"$plugin_health")" == "0" ]]

metrics=$(curl --silent --fail http://127.0.0.1:14040/infernaut/v1/metrics \
  -H 'Authorization: Bearer e2e-secret')
[[ "$metrics" == *'"requested_model":"route/private"'* ]]
[[ "$metrics" == *'"resolved_model":"mock/alpha"'* ]]

autoloaded=$(curl --silent --fail \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"mock/org/beta","messages":[{"role":"user","content":"hello"}]}')
[[ "$autoloaded" == *'"model":"org/beta"'* ]]

llama_autoloaded=$(curl --silent --fail \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"llamacpp/org/llama-beta","messages":[{"role":"user","content":"hello"}]}')
[[ "$llama_autoloaded" == *'"model":"org/llama-beta"'* ]]

plan=$(curl --silent --fail \
  http://127.0.0.1:14040/infernaut/v1/probes/plan \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"mock/alpha"}')
[[ "$(jq -r '.would_cold_start' <<<"$plan")" == "false" ]]
[[ "$(jq -r '.estimated_max_requests' <<<"$plan")" == "4" ]]

cli_plan=$(INFERNAUT_URL=http://127.0.0.1:14040 \
  INFERNAUT_API_KEY=e2e-secret \
  target/debug/infernaut probe mock/alpha --dry-run)
[[ "$(jq -r '.resolved_model' <<<"$cli_plan")" == "mock/alpha" ]]

cold_plan=$(curl --silent --fail \
  http://127.0.0.1:14040/infernaut/v1/probes/plan \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"mock/org/beta"}')
[[ "$(jq -r '.would_cold_start' <<<"$cold_plan")" == "true" ]]

cold_status=$(curl --silent --output /dev/null --write-out '%{http_code}' \
  http://127.0.0.1:14040/infernaut/v1/probes \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"mock/org/beta"}')
[[ "$cold_status" == "409" ]]

probe=$(curl --silent --fail \
  http://127.0.0.1:14040/infernaut/v1/probes \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"mock/alpha"}')
probe_id=$(jq -r '.id' <<<"$probe")
for _ in {1..50}; do
  probe=$(curl --silent --fail \
    "http://127.0.0.1:14040/infernaut/v1/probes/$probe_id" \
    -H 'Authorization: Bearer e2e-secret')
  [[ "$(jq -r '.status' <<<"$probe")" == "completed" ]] && break
  sleep 0.1
done
[[ "$(jq -r '.status' <<<"$probe")" == "completed" ]]
[[ "$(jq '[.results[] | select(.passed == true)] | length' <<<"$probe")" == "4" ]]

cached=$(curl --silent --fail \
  http://127.0.0.1:14040/infernaut/v1/probes \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"mock/alpha"}')
[[ "$(jq -r '.cached' <<<"$cached")" == "true" ]]

slow_probe=$(curl --silent --fail \
  http://127.0.0.1:14040/infernaut/v1/probes \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"mock/slow"}')
slow_id=$(jq -r '.id' <<<"$slow_probe")
for _ in {1..30}; do
  slow_state=$(curl --silent --fail \
    "http://127.0.0.1:14040/infernaut/v1/probes/$slow_id" \
    -H 'Authorization: Bearer e2e-secret')
  [[ "$(jq -r '.status' <<<"$slow_state")" == "running" ]] && break
  sleep 0.05
done
[[ "$(jq -r '.status' <<<"$slow_state")" == "running" ]]
curl --silent --fail --request DELETE \
  "http://127.0.0.1:14040/infernaut/v1/probes/$slow_id" \
  -H 'Authorization: Bearer e2e-secret' >/dev/null
for _ in {1..30}; do
  cancelled=$(curl --silent --fail \
    "http://127.0.0.1:14040/infernaut/v1/probes/$slow_id" \
    -H 'Authorization: Bearer e2e-secret')
  [[ "$(jq -r '.status' <<<"$cancelled")" == "cancelled" ]] && break
  sleep 0.1
done
[[ "$(jq -r '.status' <<<"$cancelled")" == "cancelled" ]]

preempt_probe=$(curl --silent --fail \
  http://127.0.0.1:14040/infernaut/v1/probes \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"mock/slow"}')
preempt_id=$(jq -r '.id' <<<"$preempt_probe")
for _ in {1..30}; do
  preempt_state=$(curl --silent --fail \
    "http://127.0.0.1:14040/infernaut/v1/probes/$preempt_id" \
    -H 'Authorization: Bearer e2e-secret')
  [[ "$(jq -r '.status' <<<"$preempt_state")" == "running" ]] && break
  sleep 0.05
done
[[ "$(jq -r '.status' <<<"$preempt_state")" == "running" ]]
curl --silent --fail \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"mock/alpha","messages":[{"role":"user","content":"priority request"}]}' \
  >/dev/null
for _ in {1..30}; do
  preempted=$(curl --silent --fail \
    "http://127.0.0.1:14040/infernaut/v1/probes/$preempt_id" \
    -H 'Authorization: Bearer e2e-secret')
  [[ "$(jq -r '.status' <<<"$preempted")" == "preempted" ]] && break
  sleep 0.05
done
[[ "$(jq -r '.status' <<<"$preempted")" == "preempted" ]]

curl --silent --fail \
  http://127.0.0.1:14040/v1/chat/completions \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"model":"mock/alpha","messages":[{"role":"user","content":"INFERNAUT_E2E_SIGNATURE"}]}' \
  >/dev/null
for _ in {1..30}; do
  if grep -q '"id":"e2e-signature"' target/sniffer-e2e-output/findings-*.jsonl 2>/dev/null; then
    break
  fi
  sleep 0.05
done
grep -q '"id":"e2e-signature"' target/sniffer-e2e-output/findings-*.jsonl


# Hot config reload: valid edits apply in place (cold fields are reported),
# a no-op edit is debounced, and a broken edit is refused while the previous
# generation keeps serving. Generation bumps on every attempt, applied or not.
reload_auth=(-H 'Authorization: Bearer e2e-secret')
status=$(curl --silent --fail \
  http://127.0.0.1:14040/infernaut/v1/config/status "${reload_auth[@]}")
[[ "$(jq -r '.generation' <<<"$status")" == "1" ]]
sed -i 's/catalog_refresh_seconds = 60/catalog_refresh_seconds = 90/' \
  target/e2e-live.toml
outcome=$(curl --silent --fail --request POST \
  http://127.0.0.1:14040/infernaut/v1/config/reload "${reload_auth[@]}")
[[ "$(jq -r '.applied' <<<"$outcome")" == "true" ]]
[[ "$(jq -r '.generation' <<<"$outcome")" == "2" ]]
[[ "$(jq -r '.needs_restart[]' <<<"$outcome")" == "server.catalog_refresh_seconds" ]]
[[ "$(curl --silent --fail \
  http://127.0.0.1:14040/infernaut/v1/config/status "${reload_auth[@]}" | jq -r '.generation')" == "2" ]]
outcome=$(curl --silent --fail --request POST \
  http://127.0.0.1:14040/infernaut/v1/config/reload "${reload_auth[@]}")
[[ "$(jq -r '.no_change' <<<"$outcome")" == "true" ]]
printf '\nthis = = = broken\n' >>target/e2e-live.toml
code=$(curl --silent --output /dev/null --write-out '%{http_code}' --request POST \
  http://127.0.0.1:14040/infernaut/v1/config/reload "${reload_auth[@]}")
[[ "$code" == "422" ]]
[[ "$(curl --silent http://127.0.0.1:14040/health | jq -r '.status')" == "ok" ]]
[[ -n "$(curl --silent http://127.0.0.1:14040/health | jq -r '.config_error // empty')" ]]
curl --silent --fail http://127.0.0.1:14040/v1/chat/completions \
  "${reload_auth[@]}" -H 'Content-Type: application/json' \
  --data '{"model":"mock/alpha","messages":[{"role":"user","content":"still serving"}]}' \
  >/dev/null
cp tests/e2e.toml target/e2e-live.toml
outcome=$(curl --silent --fail --request POST \
  http://127.0.0.1:14040/infernaut/v1/config/reload "${reload_auth[@]}")
[[ "$(jq -r '.applied' <<<"$outcome")" == "true" ]]
status=$(curl --silent --fail \
  http://127.0.0.1:14040/infernaut/v1/config/status "${reload_auth[@]}")
[[ "$(jq -r '.config_error' <<<"$status")" == "null" ]]

# Admin primitives: PUT /config validates before writing, backs up, reloads,
# and refuses broken edits without touching the live file; GET /config
# round-trips it; restart refuses churn (empty reason, unnecessary, uptime
# floor). Refusal paths only - an accepted restart would SIGTERM this test
# gateway and fight the trap teardown.
status=$(curl --silent --fail \
  http://127.0.0.1:14040/infernaut/v1/config/status "${reload_auth[@]}")
boot_id=$(jq -r '.boot_id' <<<"$status")
[[ "$boot_id" =~ ^[0-9a-f]{12}$ ]]
[[ "$(jq -r '.uptime_seconds' <<<"$status")" -ge 0 ]]
[[ "$(curl --silent --fail http://127.0.0.1:14040/health | jq -r '.boot_id')" == "$boot_id" ]]

curl --silent --fail \
  http://127.0.0.1:14040/infernaut/v1/config "${reload_auth[@]}" \
  --output target/e2e-config-get.toml
diff -q target/e2e-config-get.toml target/e2e-live.toml

# Comment-only edit: hot, so needs_restart stays empty for the restart checks.
cp tests/e2e.toml target/e2e-put.toml
printf '\n# e2e PUT admin variant\n' >>target/e2e-put.toml
gen_before=$(jq -r '.generation' <<<"$status")
put_out=$(curl --silent --fail --request PUT \
  http://127.0.0.1:14040/infernaut/v1/config "${reload_auth[@]}" \
  --data-binary @target/e2e-put.toml)
[[ "$(jq -r '.applied' <<<"$put_out")" == "true" ]]
[[ "$(jq -r '.generation' <<<"$put_out")" == "$((gen_before + 1))" ]]
[[ "$(jq -r '.live.config_sha256' <<<"$put_out")" == "$(jq -r '.live.written_sha256' <<<"$put_out")" ]]
diff -q target/e2e-live.toml target/e2e-put.toml
backup=$(jq -r '.backup' <<<"$put_out")
[[ -f "$backup" ]]
diff -q "$backup" tests/e2e.toml

# Restore the original bytes so the live file matches the repo config again.
put_out=$(curl --silent --fail --request PUT \
  http://127.0.0.1:14040/infernaut/v1/config "${reload_auth[@]}" \
  --data-binary @tests/e2e.toml)
[[ "$(jq -r '.applied' <<<"$put_out")" == "true" ]]
diff -q target/e2e-live.toml tests/e2e.toml

# Broken edit: refused before any write; the previous generation keeps
# serving and the live file is untouched.
gen_before=$(curl --silent --fail \
  http://127.0.0.1:14040/infernaut/v1/config/status "${reload_auth[@]}" \
  | jq -r '.generation')
code=$(curl --silent --output target/e2e-put-broken.json --write-out '%{http_code}' \
  --request PUT http://127.0.0.1:14040/infernaut/v1/config "${reload_auth[@]}" \
  --data-binary 'this = = = broken')
[[ "$code" == "422" ]]
[[ "$(jq -r '.error' <<<"$(cat target/e2e-put-broken.json)")" == "config_validation_failed" ]]
[[ -n "$(jq -r '.message' <<<"$(cat target/e2e-put-broken.json)")" ]]
[[ "$(curl --silent --fail \
  http://127.0.0.1:14040/infernaut/v1/config/status "${reload_auth[@]}" \
  | jq -r '.generation')" == "$gen_before" ]]
diff -q target/e2e-live.toml tests/e2e.toml
[[ "$(curl --silent http://127.0.0.1:14040/health | jq -r '.status')" == "ok" ]]
[[ -z "$(curl --silent http://127.0.0.1:14040/health | jq -r '.config_error // empty')" ]]

code=$(curl --silent --output target/e2e-restart-empty.json --write-out '%{http_code}' \
  --request POST http://127.0.0.1:14040/infernaut/v1/restart "${reload_auth[@]}" \
  -H 'Content-Type: application/json' --data '{"reason":"   "}')
[[ "$code" == "400" ]]
[[ "$(jq -r '.error.code' <<<"$(cat target/e2e-restart-empty.json)")" == "restart_reason_required" ]]

code=$(curl --silent --output target/e2e-restart-unnecessary.json --write-out '%{http_code}' \
  --request POST http://127.0.0.1:14040/infernaut/v1/restart "${reload_auth[@]}" \
  -H 'Content-Type: application/json' \
  --data '{"reason":"e2e churn guard test"}')
[[ "$code" == "409" ]]
[[ "$(jq -r '.error.code' <<<"$(cat target/e2e-restart-unnecessary.json)")" == "restart_unnecessary" ]]

probes=$(curl --silent --fail \
  http://127.0.0.1:14040/infernaut/v1/probes "${reload_auth[@]}")
[[ "$(jq -r 'length >= 1' <<<"$probes")" == "true" ]]
[[ "$(jq -r '.[0].id' <<<"$probes")" == "$preempt_id" ]]

# Config validate: dry-run the PUT pre-write chain. A valid document (the live
# config) reports valid with a summary; a broken document is 422 and the live
# file is byte-identical afterwards - validation is side-effect-free.
validate_out=$(curl --silent --fail --request POST \
  http://127.0.0.1:14040/infernaut/v1/config/validate "${reload_auth[@]}" \
  --data-binary @tests/e2e.toml)
[[ "$(jq -r '.valid' <<<"$validate_out")" == "true" ]]
[[ "$(jq -r '.summary.providers' <<<"$validate_out")" -ge 1 ]]
cp target/e2e-live.toml target/e2e-validate-before.toml
code=$(curl --silent --output target/e2e-validate-broken.json --write-out '%{http_code}' \
  --request POST http://127.0.0.1:14040/infernaut/v1/config/validate "${reload_auth[@]}" \
  --data-binary 'this = = = broken')
[[ "$code" == "422" ]]
[[ "$(jq -r '.error' <<<"$(cat target/e2e-validate-broken.json)")" == "config_validation_failed" ]]
cmp target/e2e-live.toml target/e2e-validate-before.toml

# Routing explain: the live gateway reproduces the CLI's routing decision -
# same payload, same engine, live catalog - so it is the RCA twin of the
# `infernaut routing explain` assertion made earlier in this script.
explain_out=$(curl --silent --fail --request POST \
  http://127.0.0.1:14040/infernaut/v1/routing/explain "${reload_auth[@]}" \
  -H 'Content-Type: application/json' \
  --data '{"route":"route/private/auto","prompt":"Architect and implement a new authentication component across the codebase."}')
[[ "$(jq -r '.selected_model' <<<"$explain_out")" == "mock/org/beta" ]]
[[ "$(jq -r '.selected_model' <<<"$explain_out")" == "$(jq -r '.selected_model' <<<"$routing_explanation")" ]]

code=$(curl --silent --output /dev/null --write-out '%{http_code}' \
  --request POST http://127.0.0.1:14040/infernaut/v1/routing/explain "${reload_auth[@]}" \
  -H 'Content-Type: application/json' \
  --data '{"route":"route/nope","prompt":"hello"}')
[[ "$code" == "404" ]]

code=$(curl --silent --output /dev/null --write-out '%{http_code}' \
  --request POST http://127.0.0.1:14040/infernaut/v1/routing/explain "${reload_auth[@]}" \
  -H 'Content-Type: application/json' \
  --data '{"route":"route/private/auto","prompt":""}')
[[ "$code" == "400" ]]

# Restart accept path on a THROWAWAY gateway. The cloud gateway is done being
# tested; stop it so 14041 is free. The production gateway's accept path is
# never exercised - only this self-terminating copy is, via INFERNAUT_RESTART_
# UPTIME_FLOOR_SECS=0 and an isolated HOME.
kill "$cloud_router_pid" 2>/dev/null || true
wait "$cloud_router_pid" 2>/dev/null || true
cloud_router_pid=""

throwaway_home=$(mktemp -d)
sed 's/127.0.0.1:14040/127.0.0.1:14041/' tests/e2e.toml >target/e2e-throwaway.toml
INFERNAUT_API_KEY=e2e-secret \
  E2E_HERMES_KEY=hermes-e2e-secret \
  HOME="$throwaway_home" \
  INFERNAUT_RESTART_UPTIME_FLOOR_SECS=0 \
  target/debug/infernaut target/e2e-throwaway.toml &
throwaway_pid=$!
for _ in {1..50}; do
  curl --silent --fail --max-time 1 http://127.0.0.1:14041/health >/dev/null && break
  sleep 0.2
done
curl --silent --fail http://127.0.0.1:14041/health >/dev/null

restart_accept=$(curl --silent --write-out $'\n%{http_code}' \
  --request POST http://127.0.0.1:14041/infernaut/v1/restart \
  -H 'Authorization: Bearer e2e-secret' \
  -H 'Content-Type: application/json' \
  --data '{"reason":"e2e accept path","force":true}')
restart_accept_status="${restart_accept##*$'\n'}"
restart_accept_body="${restart_accept%$'\n'*}"
[[ "$restart_accept_status" == "202" ]]
[[ "$(jq -r '.restarting' <<<"$restart_accept_body")" == "true" ]]

# The gateway SIGTERMs itself after the 202 flush; assert it exits within 15s
# (the graceful drain path). A zombie or a gone pid counts as exited.
exited=0
for _ in {1..75}; do
  if [[ ! -r /proc/"$throwaway_pid"/status ]]; then
    exited=1
    break
  fi
  state=$(sed -n 's/^State:[[:space:]]*\([A-Z]\+\).*/\1/p' /proc/"$throwaway_pid"/status 2>/dev/null || true)
  if [[ "$state" == "Z" ]]; then
    exited=1
    break
  fi
  sleep 0.2
done
[[ "$exited" == "1" ]]
wait "$throwaway_pid" 2>/dev/null || true

# MCP stdio session against the test gateway: the new config_validate and
# routing_explain tools, plus events_tail and the restart guard, over real
# newline-delimited JSON-RPC.
mcp_toml=$(<tests/e2e.toml)
{
  printf '%s\n' \
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"e2e","version":"0"}}}' \
    '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
    '{"jsonrpc":"2.0","id":2,"method":"tools/list"}'
  jq -cn --arg toml "$mcp_toml" \
    '{jsonrpc:"2.0",id:3,method:"tools/call",params:{name:"config_validate",arguments:{toml:$toml}}}'
  jq -cn '{jsonrpc:"2.0",id:4,method:"tools/call",params:{name:"routing_explain",arguments:{route:"route/private/auto",prompt:"Architect and implement a new authentication component across the codebase."}}}'
  jq -cn '{jsonrpc:"2.0",id:5,method:"tools/call",params:{name:"events_tail",arguments:{limit:5}}}'
  jq -cn '{jsonrpc:"2.0",id:6,method:"tools/call",params:{name:"restart_request",arguments:{reason:""}}}'
} | target/debug/infernaut-mcp --profile server --key e2e-secret --url http://127.0.0.1:14040 \
  >target/e2e-mcp-out.jsonl

[[ "$(jq -r 'select(.id == 2) | .result.tools | length' <target/e2e-mcp-out.jsonl)" == "14" ]]
[[ "$(jq -r 'select(.id == 3) | .result.isError' <target/e2e-mcp-out.jsonl)" == "false" ]]
[[ "$(jq -r 'select(.id == 4) | .result.isError' <target/e2e-mcp-out.jsonl)" == "false" ]]
[[ "$(jq -r 'select(.id == 4) | .result.content[0].text' <target/e2e-mcp-out.jsonl)" == *"mock/org/beta"* ]]
[[ "$(jq -r 'select(.id == 5) | .result.isError' <target/e2e-mcp-out.jsonl)" == "false" ]]
[[ -n "$(jq -r 'select(.id == 5) | .result.content[0].text' <target/e2e-mcp-out.jsonl)" ]]
[[ "$(jq -r 'select(.id == 6) | .result.isError' <target/e2e-mcp-out.jsonl)" == "true" ]]
[[ "$(jq -r 'select(.id == 6) | .result.content[0].text' <target/e2e-mcp-out.jsonl)" == *"restart_reason_required"* ]]
echo "Infernaut end-to-end test passed"
