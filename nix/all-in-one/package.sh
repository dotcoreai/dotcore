#!/usr/bin/env bash
set -Eeuo pipefail

# Real-package wiring and normal-shutdown smoke; backend semantics have their own tests.

work=$(mktemp -d "${TMPDIR:?}/dotcore-package.XXXXXXXX")
launcher=${DOTCORE_PACKAGE_LAUNCHER:?launcher is required}
dotc=${DOTCORE_PACKAGE_BACKEND_COMMAND:?backend command is required}
launcher_pid=''
add_pid=''
cleanup() {
  local status=$?
  trap - EXIT INT TERM
  if [[ -n "$launcher_pid" ]]; then
    kill -TERM "$launcher_pid" 2>/dev/null || true
    wait "$launcher_pid" 2>/dev/null || true
  fi
  if [[ -n "$add_pid" ]]; then
    kill -TERM "$add_pid" 2>/dev/null || true
    wait "$add_pid" 2>/dev/null || true
  fi
  if ((status != 0)); then
    cat "$work"/*.err 2>/dev/null >&2 || true
  fi
  rm -rf -- "$work"
  exit "$status"
}
trap cleanup EXIT INT TERM
fail() {
  echo "package smoke: $*" >&2
  exit 1
}

export HOME="$work/home" XDG_STATE_HOME="$work/state" XDG_CACHE_HOME="$work/cache"
export XDG_RUNTIME_DIR="$work/runtime" DOTCORE_SITE_DIR="$work/site"
export SSL_CERT_FILE="${DOTCORE_PACKAGE_CA_BUNDLE:?CA bundle is required}"
# Unassignable inherited listeners make startup fail unless the flags every run passes win.
export DOTCORE_MANAGEMENT_ADDR=192.0.2.1:1 DOTCORE_INFERENCE_ADDR=192.0.2.1:1
mkdir -m 700 "$HOME" "$XDG_STATE_HOME" "$XDG_CACHE_HOME" "$XDG_RUNTIME_DIR"

# An unattended first launch must leave the missing site and private stage untouched.
if env -u DOTCORE_CATALOG_DIR "$launcher" >"$work/first.out" 2>"$work/first.err"; then
  fail 'missing site was initialized without a terminal'
fi
[[ ! -e "$DOTCORE_SITE_DIR" ]] || fail 'first launch created a site'
[[ -z $(find "$XDG_RUNTIME_DIR" -mindepth 1 -print -quit) ]] || fail 'first launch left a private stage'
grep -Fq 'site setup did not complete; services were not started' "$work/first.err" ||
  fail 'missing first-run refusal diagnostic'

grep -Fxq "dotcore: starting as manager (node folder: $DOTCORE_SITE_DIR)" "$work/first.err" ||
  fail 'manager role line missing'

# Root path flags are validated before any service starts.
expect_usage_failure() {
  local label=$1 message=$2
  shift 2
  local status=0
  "$launcher" "$@" >"$work/flag.out" 2>"$work/flag.err" || status=$?
  ((status == 2)) || fail "$label exited with $status, expected 2"
  grep -Fxq "$message" "$work/flag.err" || fail "$label diagnostic: $(cat "$work/flag.err")"
}
for option in --auth --no-auth; do
  expect_usage_failure "repeated $option" 'dotcore: choose --auth or --no-auth only once' "$option" "$option"
done
expect_usage_failure 'conflicting authentication options' 'dotcore: choose --auth or --no-auth only once' --auth --no-auth
expect_usage_failure 'repeated site dir' \
  'dotcore: --site-dir requires one directory and may be supplied only once' \
  --site-dir "$work/a" --site-dir "$work/b"
expect_usage_failure 'missing cache dir value' \
  'dotcore: --cache-dir requires one directory and may be supplied only once' \
  --cache-dir

# A worker folder is a joined node: the role is reported and the manager-only catalog flag refused.
joined_site="$work/joined-site"
mkdir -m 700 "$joined_site"
: >"$joined_site/worker.yaml"
status=0
"$launcher" --site-dir "$joined_site" --catalog-dir "$work/catalog" \
  >"$work/joined.out" 2>"$work/joined.err" || status=$?
((status == 2)) || fail "joined node with --catalog-dir exited with $status, expected 2"
grep -Fxq "dotcore: starting as joined node (node folder: $joined_site)" "$work/joined.err" ||
  fail "joined role line missing: $(cat "$work/joined.err")"
grep -Fxq 'dotcore: --catalog-dir applies to a manager; a joined node has no master catalog' "$work/joined.err" ||
  fail "joined catalog-dir diagnostic: $(cat "$work/joined.err")"
expect_usage_failure 'joined node with --auth' 'dotcore: --auth applies only to a site manager' \
  --site-dir "$joined_site" --auth

# An unknown backend role fails closed instead of defaulting to a manager. The backend it asked
# already saw the source the launcher was built from.
status=0
DOTCORE_PACKAGE_SOURCE_FILE="$work/role.source" \
  "${DOTCORE_PACKAGE_UNKNOWN_ROLE_LAUNCHER:?unknown role fixture is required}" \
  >"$work/role.out" 2>"$work/role.err" || status=$?
((status == 1)) || fail "unknown role exited with $status, expected 1"
grep -Fxq 'dotcore: backend reported an unknown node role: bogus' "$work/role.err" ||
  fail "unknown role diagnostic: $(cat "$work/role.err")"
[[ "$(cat "$work/role.source")" == "${DOTCORE_PACKAGE_FIXTURE_SOURCE:?fixture source is required}" ]] ||
  fail "packaged source handed to the backend: $(cat "$work/role.source")"

# A successful initialization command that publishes no site inputs must not start services.
init_fixture=${DOTCORE_PACKAGE_INIT_FIXTURE_LAUNCHER:?initialization fixture is required}
markers="$work/no-publication-markers"
declined_root="$work/no-publication"
mkdir -m 700 "$markers"

run_no_publication() {
  local site_dir=$1
  env -u DOTCORE_CATALOG_DIR DOTCORE_SITE_DIR="$site_dir" \
    DOTCORE_PACKAGE_MARKER_DIR="$markers" \
    "$init_fixture" >"$work/no-publication.out" 2>"$work/no-publication.err"
}

assert_no_publication_refusal() {
  local label=$1
  local detail
  detail="stderr=$(cat "$work/no-publication.err") stdout=$(cat "$work/no-publication.out")"
  grep -Fq 'site setup did not complete; services were not started' "$work/no-publication.err" ||
    fail "$label did not report incomplete setup; $detail"
  ! grep -Fq 'readiness' "$work/no-publication.err" || fail "$label reached backend readiness; $detail"
  [[ -z $(find "$markers" -mindepth 1 -print -quit) ]] || fail "$label started a service command"
  [[ -z $(find "$XDG_RUNTIME_DIR" -mindepth 1 -print -quit) ]] || fail "$label left a private stage"
}

if run_no_publication "$declined_root/.dotcore/site"; then
  fail 'declined initialization started services without a published site'
fi
assert_no_publication_refusal 'declined initialization'
[[ ! -e "$declined_root" ]] || fail 'declined initialization created the site tree'

for published in site.yaml node.yaml; do
  partial_root="$work/partial-$published"
  partial_site="$partial_root/.dotcore/site"
  mkdir -p "$partial_site"
  printf '%s\n' "$published contents" >"$partial_site/$published"
  if run_no_publication "$partial_site"; then
    fail "partial publication of $published started services"
  fi
  assert_no_publication_refusal "partial publication of $published"
  [[ "$(cat "$partial_site/$published")" == "$published contents" ]] ||
    fail "partial publication of $published changed its input"
  [[ ! -e "$partial_site.lock" ]] || fail "partial publication of $published created a site lock"
  rm -rf -- "$partial_root"
done

# `site init` sees the private, management and inference addresses it would lock the host to:
# inherited ones, and --private-addr; a flag replaces its own inherited variable.
init_env="$work/init-listener-addrs"
expect_init_env() {
  local expected=$1 seen
  shift
  rm -f -- "$init_env"
  env -u DOTCORE_CATALOG_DIR -u DOTCORE_PRIVATE_ADDR -u DOTCORE_MANAGEMENT_ADDR -u DOTCORE_INFERENCE_ADDR \
    DOTCORE_SITE_DIR="$declined_root/.dotcore/site" DOTCORE_PACKAGE_INIT_ENV_FILE="$init_env" \
    "$@" >/dev/null 2>&1 || true
  seen=$(cat "$init_env")
  [[ "$seen" == "$expected" ]] || fail "site init saw '$seen', expected '$expected' (arguments: $*)"
}
inherited=(DOTCORE_PRIVATE_ADDR=127.0.0.1:6003 DOTCORE_MANAGEMENT_ADDR=127.0.0.1:6001
  DOTCORE_INFERENCE_ADDR=127.0.0.1:6002)
expect_init_env 'unset unset unset' "$init_fixture"
for option in --auth --no-auth; do
  expect_init_env 'unset unset unset' "$init_fixture" "$option"
  grep -Fxq -- "$option" "$init_env.args" || fail "site init did not receive $option"
done
expect_init_env '127.0.0.1:6003 127.0.0.1:6001 127.0.0.1:6002' "${inherited[@]}" "$init_fixture"
expect_init_env '0.0.0.0:50053 unset unset' "${inherited[@]}" "$init_fixture" \
  --private-addr 0.0.0.0:50053 --management-port 6101 --inference-port 6102
rm -rf -- "$markers"
# A manager always serves its private listener, so the site needs the trust `site init` creates.
# Supplying a password selects protected setup without a separate flag.
administrator_password='package smoke administrator password'
env -u DOTCORE_PRIVATE_ADDR -u DOTCORE_MANAGEMENT_ADDR -u DOTCORE_INFERENCE_ADDR \
  "$dotc" site init --non-interactive \
  --site-dir "$DOTCORE_SITE_DIR" --host 127.0.0.1 --inference simulated --applications simulated \
  --administrator-password-stdin <<<"$administrator_password" \
  >"$work/site-init.out" 2>"$work/site-init.err" || fail "site init failed: $(cat "$work/site-init.err")"
# The fixture intentionally adds an API key. Check that the launcher leaves all other site inputs
# unchanged. Canonical site YAML writes record lists under a top-level field.
site_fingerprint() {
  sed '/^apiKeys:/,/^[[:alpha:]]/{ /^apiKeys:/d; /^[[:alpha:]]/!d; }' "$DOTCORE_SITE_DIR/site.yaml" |
    sha256sum || return 1
  sha256sum "$DOTCORE_SITE_DIR/node.yaml"
}
site_before=$(site_fingerprint)

# The empty gRPC-Web request frame stays separate from the authorization header on stdin.
list_models_request="$work/list-models-request"
printf '\0\0\0\0\0' >"$list_models_request"

# Asks the management listener on a loopback port for the catalog over gRPC-Web, as the console
# does through Caddy, with the local credential of the running site in the folder $2.
list_models() {
  local credential
  credential=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["credential"])' \
    "$2/access/local-credential.json") || return 1
  printf 'Authorization: Bearer %s\n' "$credential" |
    curl -fsS --max-time 5 -H 'Content-Type: application/grpc-web+proto' \
      -H 'x-grpc-web: 1' -H @- --data-binary "@$list_models_request" \
      "http://127.0.0.1:$1/dotcore.catalog.v1.CatalogService/ListModels"
}

# Asks the same without a credential. Browser requests can name the console host while dialing loopback.
list_models_anonymously() {
  local -a headers=()
  if [[ -n ${2:-} ]]; then headers+=(-H "Origin: $2"); fi
  if [[ -n ${3:-} ]]; then headers+=(-H "Host: $3"); fi
  curl -fsS -D - --max-time 5 -H 'Content-Type: application/grpc-web+proto' \
    -H 'x-grpc-web: 1' "${headers[@]}" --data-binary "@$list_models_request" \
    "http://127.0.0.1:$1/dotcore.catalog.v1.CatalogService/ListModels"
}

# Issue only for the temporary site, using the CLI's local management credential. Keep the returned
# secret in the shell and pass its header on stdin, not in curl's process arguments.
create_inference_key() {
  "$dotc" api-key create --name 'Package smoke' --site-dir "$1" --manager "127.0.0.1:$2" \
    --yaml --reveal-secrets 2>/dev/null |
    sed -nE 's/^secret: (dotcore_[[:alnum:]_-]+)$/\1/p'
}

curl_with_key() {
  local key=$1
  shift
  if [[ -n "$key" ]]; then
    printf 'Authorization: Bearer %s\n' "$key" | curl -H @- "$@"
  else
    curl "$@"
  fi
}

assert_empty_model_list() {
  python3 - "$1" <<'PY'
import json
from pathlib import Path
import sys
assert json.loads(Path(sys.argv[1]).read_text()) == {"object": "list", "data": []}, "fresh route table changed"
PY
}

assert_inference_refused() {
  local authority=$1 key=${2:-} status
  status=$(curl_with_key "$key" -sS --max-time 5 -o "$work/inference-refusal" -w '%{http_code}' \
    -H "Host: $authority" "http://127.0.0.1:${authority##*:}/v1/models") ||
    fail "inference request failed for $authority"
  [[ "$status" == 401 ]] || fail "inference on $authority returned HTTP $status, expected 401"
  python3 - "$work/inference-refusal" <<'PY'
import json
from pathlib import Path
import sys

error = json.loads(Path(sys.argv[1]).read_text())["error"]
assert error["type"] == "authentication_error", "wrong inference error type"
assert isinstance(error["message"], str) and error["message"], "missing inference error message"
assert "param" in error and "code" in error, "not an OpenAI error"
PY
}

# The console, and only the console, carries the browser protections: scripts could read the session
# token, so the policy allows only its own files and forbids framing.
assert_browser_protections() {
  local public=$1 key=$2 path headers
  for path in / /console /assets-missing; do
    headers=$(curl -fsS -D - -o /dev/null "http://127.0.0.1:$public$path" | tr -d '\r')
    for line in \
      "content-security-policy: default-src 'none'; script-src 'self'; style-src 'self'; style-src-attr 'unsafe-inline'; img-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'self'; object-src 'none'; frame-ancestors 'none'" \
      'referrer-policy: no-referrer' 'x-content-type-options: nosniff' 'x-frame-options: DENY'; do
      grep -Fxiq -- "$line" <<< "$headers" || fail "console path $path lacks '$line': $headers"
    done
  done
  headers=$(curl_with_key "$key" -fsS --max-time 5 -D - -o /dev/null "http://127.0.0.1:$public/v1/models")
  ! grep -qi 'content-security-policy\|x-frame-options' <<< "$headers" ||
    fail "inference response carries the console policy: $headers"
}

# The startup banner names the console and the API at the node host, and none of the internal
# listeners or paths; redirected to a file, it carries no color codes.
assert_banner() {
  local log=$1 host=$2 public=$3 banner line
  banner=$(sed -n '/Dotcore is running/,/Ctrl+C to stop/p' "$log")
  [[ -n "$banner" ]] || fail "no startup banner: $(tail -n 20 "$log")"
  for line in "  Dotcore is running" "  Console     http://$host:$public" \
    "  OpenAI API  http://$host:$public/v1" \
    "  Warning: HTTP is not encrypted. Others on the network can read credentials and traffic." \
    "  If authentication is disabled, anyone who can reach the site can change it and use your models."; do
    grep -Fxq -- "$line" <<< "$banner" || fail "banner lacks '$line': $banner"
  done
  ! grep -q $'\e' <<< "$banner" || fail "redirected banner has color codes: $banner"
  ! grep -Eq 'Management API|Manager private listener|Direct inference API|Master catalog|Cache:' <<< "$banner" ||
    fail "banner names internal listeners or paths: $banner"
}

# The listeners bind only the node host (127.0.0.1 in these sites). Linux routes all of 127.0.0.0/8
# to this machine, so another loopback address must refuse them; macOS configures no such address.
assert_node_host_only() {
  local port
  if [[ "$(uname -s)" != Linux ]]; then
    echo "package smoke: skipping the other-address check: this system has no second loopback address" >&2
    return 0
  fi
  for port in "$@"; do
    ! curl -s --max-time 2 -o /dev/null "http://127.0.0.2:$port/" ||
      fail "the listener on port $port answered on 127.0.0.2, not only on the node host"
  done
}

ports() {
  python3 - <<'PY'
import socket
with socket.socket() as public, socket.socket() as inference, socket.socket() as management:
    public.bind(("0.0.0.0", 0))
    inference.bind(("0.0.0.0", 0))
    management.bind(("127.0.0.1", 0))
    print(public.getsockname()[1], inference.getsockname()[1], management.getsockname()[1])
PY
}

# Retry only a diagnosed bind collision; other startup failures must stay visible.
ready=false
for ((retry = 0; retry < 5; retry++)); do
  read -r public inference management < <(ports)
  env -u DOTCORE_CATALOG_DIR "$launcher" --public-port "$public" --inference-port "$inference" \
    --management-port "$management" \
    >"$work/launcher.out" 2>"$work/launcher.err" &
  launcher_pid=$!
  deadline=$((SECONDS + 30))
  while ((SECONDS < deadline)); do
    # The banner follows backend listener readiness; the console response confirms Caddy is ready.
    if grep -Fq 'Dotcore is running' "$work/launcher.err" &&
      curl -fs --max-time 1 "http://127.0.0.1:$public/" >"$work/index"; then
      ready=true
      break
    fi
    if ! kill -0 "$launcher_pid" 2>/dev/null; then break; fi
    sleep .1
  done
  if [[ "$ready" == true ]]; then break; fi
  if kill -0 "$launcher_pid" 2>/dev/null; then fail 'launcher timed out before readiness'; fi
  wait "$launcher_pid" || true
  launcher_pid=''
  if ((retry < 4)) && grep -Eiq 'address already in use|EADDRINUSE' "$work/launcher.err"; then
    [[ -z $(find "$XDG_RUNTIME_DIR" -mindepth 1 -print -quit) ]] || fail 'bind failure left a private stage'
    continue
  fi
  fail 'launcher exited before readiness'
done
[[ "$ready" == true ]] || fail 'bind-collision retries exhausted'
assert_node_host_only "$public" "$inference"

# Exercise the packaged Caddy routes and both selected listeners, not backend semantics.
grep -Fqi '<!doctype html>' "$work/index" || fail 'production frontend was not served'
inference_key=$(create_inference_key "$DOTCORE_SITE_DIR" "$management") || fail 'could not issue a fixture API key'
[[ -n "$inference_key" ]] || fail 'the fixture API key was not returned'
for port in "$public" "$inference"; do
  assert_inference_refused "127.0.0.1:$port"
  curl_with_key "$inference_key" -fsS --max-time 5 "http://127.0.0.1:$port/v1/models" >"$work/models-$port" ||
    fail "inference on port $port refused the fixture API key"
done
cmp -s "$work/models-$public" "$work/models-$inference" || fail 'public and direct inference disagree'
assert_empty_model_list "$work/models-$public"
curl -fsS "http://127.0.0.1:$public/config.js" |
  grep -Fq 'window.__DOTCORE_CONFIG__ = {"managementOrigin":"same-origin","inferenceOrigin":"same-origin"};' ||
  fail 'packaged frontend configuration is not same-origin'
list_models "$public" "$DOTCORE_SITE_DIR" >"$work/list-models" || fail 'Management did not respond through Caddy'
grep -aqE 'grpc-status: ?0' "$work/list-models" || fail 'Management did not respond through Caddy'
list_models "$management" "$DOTCORE_SITE_DIR" | grep -aqE 'grpc-status: ?0' || fail 'launcher ignored --management-port'
for port in "$public" "$management"; do
  list_models_anonymously "$port" | tr -d '\r' | grep -aqiE '^grpc-status: ?16$' ||
    fail "management on port $port answered a call without a credential"
done
[[ $(curl -sS -o /dev/null -w '%{http_code}' "http://127.0.0.1:$public/console") == 200 ]] ||
  fail 'Console fallback is unavailable'
[[ $(curl_with_key "$inference_key" -sS --max-time 5 -o /dev/null -w '%{http_code}' \
  "http://127.0.0.1:$public/v1/unknown") == 404 ]] ||
  fail 'unknown inference path fell through to the frontend'
catalog_model=$(sed -nE 's/^modelId: "(.*)"$/\1/p' \
  "$(find "${DOTCORE_PACKAGE_CATALOG:?Catalog is required}/models" -name '*.yaml' | sort | head -n 1)")
[[ -n "$catalog_model" ]] || fail 'packaged catalog has no model to look for'
grep -aFq "$catalog_model" "$work/list-models" || fail "packaged catalog was not selected: no $catalog_model"
assert_browser_protections "$public" "$inference_key"
unset inference_key
assert_banner "$work/launcher.err" 127.0.0.1 "$public"

# A normal stop must release the private stage and every listener.
kill -TERM "$launcher_pid"
wait "$launcher_pid" || fail 'launcher did not stop normally'
launcher_pid=''
[[ -z $(find "$XDG_RUNTIME_DIR" -mindepth 1 -print -quit) ]] || fail 'private frontend stage remains'
[[ "$site_before" == "$(site_fingerprint)" ]] ||
  fail 'existing site inputs changed outside the fixture API key'
python3 - "$public" "$inference" "$management" <<'PY'
import socket
import sys

public, inference, management = map(int, sys.argv[1:4])
for host, port in [("0.0.0.0", public), ("0.0.0.0", inference), ("127.0.0.1", management)]:
    with socket.socket() as listener:
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listener.bind((host, port))
        listener.listen()
PY

# A node added through the running manager records the port its private listener binds; the manager
# binds the port the launcher gets as --private-addr or inherits, and the site default otherwise.
port_site="$work/port-site"
port_node="$work/port-node"
port_token="$work/port-join.token"
env -u DOTCORE_PRIVATE_ADDR -u DOTCORE_MANAGEMENT_ADDR -u DOTCORE_INFERENCE_ADDR \
  "$dotc" site init --non-interactive \
  --site-dir "$port_site" --host 127.0.0.1 --inference simulated --applications simulated \
  --administrator-password-stdin <<<"$administrator_password" \
  >"$work/port-init.out" 2>"$work/port-init.err" ||
  fail "site init failed: $(cat "$work/port-init.err")"
read -r private_port node_private_port _ < <(ports)

# Starts the manager on the port site and records its private, management and public ports once
# the private listener accepts connections and the launcher prints its summary. With `keep` the
# manager stays running. A diagnosed bind collision retries.
bound_port=''
port_management=''
port_inference=''
port_public=''
start_port_manager() {
  local mode=$1 keep=${2:-} access=${3:-} inference_host=${4:-127.0.0.1}
  local log="$work/port-$mode.err" public inference management bound='' ready retry
  local -a run
  for ((retry = 0; retry < 5; retry++)); do
    read -r public inference management < <(ports)
    case "$mode" in
      flagged)
        run=(env -u DOTCORE_PRIVATE_ADDR "$launcher" --public-port "$public" --inference-port "$inference"
          --management-port "$management" --private-addr "127.0.0.1:$private_port") ;;
      inherited)
        run=(env DOTCORE_PUBLIC_PORT="$public" DOTCORE_INFERENCE_ADDR="$inference_host:$inference"
          DOTCORE_MANAGEMENT_ADDR="127.0.0.1:$management" DOTCORE_PRIVATE_ADDR="127.0.0.1:$private_port"
          "$launcher") ;;
      default)
        run=(env -u DOTCORE_PRIVATE_ADDR "$launcher" --public-port "$public" --inference-port "$inference"
          --management-port "$management") ;;
    esac
    if [[ "$access" == routes ]]; then
      run+=(--auth --catalog-dir "${DOTCORE_PACKAGE_SIMULATED_CATALOG:?simulated catalog is required}")
    fi
    env -u DOTCORE_CATALOG_DIR DOTCORE_SITE_DIR="$port_site" "${run[@]}" >/dev/null 2>"$log" &
    launcher_pid=$!
    ready=false
    for ((attempt = 0; attempt < 300; attempt++)); do
      # Backend logs color their fields even without a terminal.
      bound=$(sed -E $'s/\x1b\\[[0-9;]*m//g' "$log" |
        sed -nE 's/.*manager private listener bound.* address=[^ ]*:([0-9]+).*/\1/p' | head -n 1)
      if [[ -n "$bound" ]] && grep -Fq 'Dotcore is running' "$log" &&
        python3 -c 'import socket, sys; socket.create_connection(("127.0.0.1", int(sys.argv[1])), 1).close()' "$bound" 2>/dev/null; then
        ready=true
        break
      fi
      if ! kill -0 "$launcher_pid" 2>/dev/null; then break; fi
      sleep .1
    done
    if "$ready"; then break; fi
    if kill -0 "$launcher_pid" 2>/dev/null; then
      fail "$mode manager bound no reachable private listener: $(grep -a 'private listener' "$log" || tail -n 20 "$log")"
    fi
    wait "$launcher_pid" || true
    launcher_pid=''
    if ((retry < 4)) && grep -Eiq 'address already in use|EADDRINUSE' "$log"; then continue; fi
    fail "$mode manager exited before readiness: $(tail -n 20 "$log")"
  done
  "$ready" || fail "$mode manager bind-collision retries exhausted"

  # An inherited run serves every listener where its variables say.
  if [[ "$mode" == inherited ]]; then
    curl -fsS --max-time 5 "http://127.0.0.1:$public/" | grep -Fqi '<!doctype html>' ||
      fail 'inherited DOTCORE_PUBLIC_PORT does not serve the console'
    if [[ "$access" != open ]]; then
      assert_inference_refused "127.0.0.1:$inference"
      list_models "$public" "$port_site" | grep -aqE 'grpc-status: ?0' ||
        fail 'inherited DOTCORE_MANAGEMENT_ADDR is not reached through Caddy'
      list_models "$management" "$port_site" | grep -aqE 'grpc-status: ?0' ||
        fail 'inherited DOTCORE_MANAGEMENT_ADDR is not where management listens'
    fi
  fi

  bound_port=$bound
  port_management=$management
  port_inference=$inference
  port_public=$public
  if [[ "$keep" == keep ]]; then return; fi
  kill -TERM "$launcher_pid"
  wait "$launcher_pid" || fail "$mode manager did not stop normally"
  launcher_pid=''
}

# The flagged manager keeps running while a node joins it through its management port.
start_port_manager flagged keep
[[ "$bound_port" == "$private_port" ]] ||
  fail "manager private listener bound port $bound_port with --private-addr, expected $private_port"
"$dotc" node add --site-dir "$port_site" --manager "127.0.0.1:$port_management" --yes \
  --token-file "$port_token" \
  >"$work/port-add.out" 2>"$work/port-add.err" &
add_pid=$!
for ((attempt = 0; attempt < 300; attempt++)); do
  if [[ -s "$port_token" ]] || ! kill -0 "$add_pid" 2>/dev/null; then break; fi
  sleep .1
done
[[ -s "$port_token" ]] || fail "node add published no token: $(cat "$work/port-add.err")"
# The node listens on its own private port while it joins, at a host every platform resolves to
# 127.0.0.1, since a Nix build can't add loopback aliases.
env -u DOTCORE_PRIVATE_ADDR "$dotc" node join --yes --site-dir "$port_node" --name 'Port node' \
  --host localhost --private-port "$node_private_port" --inference simulated \
  --applications simulated --token-file "$port_token" \
  >"$work/port-join.out" 2>"$work/port-join.err" ||
  fail "node join failed: $(cat "$work/port-join.err")"
wait "$add_pid" || fail "node add failed: $(cat "$work/port-add.err")"
add_pid=''
recorded_port=$(sed -nE 's|^ *privateEndpoint: https://[^:/]+:([0-9]+)/?$|\1|p' "$port_node/worker.yaml")
[[ "$recorded_port" == "$private_port" ]] ||
  fail "worker.yaml recorded manager private port ${recorded_port:-<none>}, expected $private_port"
kill -TERM "$launcher_pid"
wait "$launcher_pid" || fail 'flagged manager did not stop normally'
launcher_pid=''

# The dev shell case: an inherited DOTCORE_PRIVATE_ADDR alone gives the manager the recorded port.
start_port_manager inherited
[[ "$bound_port" == "$recorded_port" ]] ||
  fail "manager private listener bound port $bound_port with an inherited address, joined node recorded $recorded_port"
assert_banner "$work/port-inherited.err" 127.0.0.1 "$port_public"

# With neither, the manager falls back to 50053, so the comparisons above detect a mismatch.
start_port_manager default
[[ "$bound_port" == 50053 && "$bound_port" != "$recorded_port" ]] ||
  fail "manager without a private address bound port $bound_port, expected 50053"

# The launcher lists --add-share-file in its usage on stdout and exits 0. The installer
# (installer/install.sh) probes `dotcore --help` for this literal to tell a Dotcore that can add
# a share from one that cannot; its tests (installer/test/install-test.py) fake the same line.
"$launcher" --help >"$work/help.out" 2>"$work/help.err" || fail 'launcher --help did not exit 0'
grep -Fq -- '--add-share-file <path>' "$work/help.out" || fail "usage lacks --add-share-file: $(cat "$work/help.out")"
[[ ! -s "$work/help.err" ]] || fail "--help wrote to stderr: $(cat "$work/help.err")"
grep -Fxq 'Usage: dotcore [OPTIONS]' "$work/help.out" || fail 'missing short usage'
grep -Fxq '  dotcore --auth' "$work/help.out" || fail 'missing protected setup example'
grep -Fq -- '--no-auth' "$work/help.out" || fail 'missing explicit open option'
! grep -q $'\033' "$work/help.out" || fail 'redirected help contains terminal escapes'
"$launcher" -h >"$work/short-help.out"
cmp "$work/help.out" "$work/short-help.out" || fail 'short and long help differ'

# Polls a condition every 0.1s for up to 30s, stopping early once the launcher has exited; fails
# with the description and the end of the log when the condition never holds.
wait_until() {
  local log=$1 description=$2 attempt
  shift 2
  for ((attempt = 0; attempt < 300; attempt++)); do
    if "$@"; then return; fi
    if ! kill -0 "$launcher_pid" 2>/dev/null; then break; fi
    sleep .1
  done
  "$@" || fail "$description: $(tail -n 20 "$log")"
}

# The share string file is deleted when the arguments are refused, and is never printed.
share_secret='dcshare1.package-test-share-string'
write_share_file() {
  printf '%s\n' "$share_secret" >"$1"
  chmod 600 "$1"
}
# A path ending in a newline must not consume the file beside it.
printf 'untouched' >"$work/share-refused"
refused_share="$work/share-refused"$'\n'
write_share_file "$refused_share"
status=0
"$launcher" --add-share-file "$refused_share" --site-dir >"$work/share-refused.out" 2>"$work/share-refused.err" ||
  status=$?
((status == 2)) || fail "refused arguments with a share file exited with $status, expected 2"
[[ ! -e "$refused_share" ]] || fail 'refused arguments left the share file'
[[ $(cat "$work/share-refused") == untouched ]] || fail 'refusal changed the neighboring file'
! grep -Fq "$share_secret" "$work/share-refused.out" "$work/share-refused.err" || fail 'a refusal printed the share string'

# A share path that isn't a plain file is refused before the launcher takes it, and stays.
mkdir "$work/share-folder"
write_share_file "$work/share-folder/kept"
ln -s "$work/share-folder/kept" "$work/share-link"
for refused in "$work/share-folder" "$work/share-link"; do
  expect_usage_failure "share path $refused" \
    'dotcore: --add-share-file requires a regular file, not a directory or a link' \
    --add-share-file "$refused"
  [[ -e "$refused" ]] || fail "the refused share path $refused was deleted"
done
[[ "$(cat "$work/share-folder/kept")" == "$share_secret" ]] || fail 'a refused share path lost its file'

# A joined node folder cannot add shares: it says so, deletes the file and starts as usual.
write_share_file "$work/share-joined"
env -u DOTCORE_PRIVATE_ADDR "$launcher" --site-dir "$port_node" --add-share-file "$work/share-joined" \
  >"$work/share-joined.out" 2>"$work/share-joined.err" &
launcher_pid=$!
wait_until "$work/share-joined.err" 'joined node did not start with a share file' \
  grep -Fq 'Dotcore joined node is serving' "$work/share-joined.err"
grep -Fxq "dotcore: shares are added through the site's manager, not this joined node; add the share from that site's console" "$work/share-joined.err" ||
  fail "joined node share diagnostic: $(cat "$work/share-joined.err")"
[[ ! -e "$work/share-joined" ]] || fail 'joined node kept the share file'
[[ -z $(find "$XDG_RUNTIME_DIR" -name 'share-string' -print -quit) ]] || fail 'joined node left a share file in its runtime folder'
! grep -Fq "$share_secret" "$work/share-joined.out" "$work/share-joined.err" || fail 'joined node printed the share string'
kill -TERM "$launcher_pid"
wait "$launcher_pid" || fail 'joined node did not stop normally'
launcher_pid=''

# Starts a manager on the port site with a share file, as the installer hands it over, and sets
# `public`, `management` and `share_dir`. A launcher given $1 runs; $2 is the add's outcome for the
# wrapped fixture, which records what the add received.
share_dir=''
start_share_manager() {
  local binary=$1 mode=$2
  share_dir="$work/share-add-$mode"
  mkdir -m 700 "$share_dir"
  write_share_file "$share_input"
  read -r public inference management < <(ports)
  env -u DOTCORE_CATALOG_DIR -u DOTCORE_PRIVATE_ADDR DOTCORE_SITE_DIR="$port_site" \
    DOTCORE_PACKAGE_SHARE_DIR="$share_dir" DOTCORE_PACKAGE_SHARE_MODE="$mode" \
    "$binary" --public-port "$public" --inference-port "$inference" --management-port "$management" \
    --private-addr "127.0.0.1:$private_port" --add-share-file "$share_input" \
    >"$work/share-$mode.out" 2>"$work/share-$mode.err" &
  launcher_pid=$!
}

# Succeeds once the manager of the $1 run serves, the add printed the line matching $2, and the
# launcher no longer holds the file.
share_add_ended() {
  local mode=$1 outcome=$2
  grep -Fq 'Dotcore is running' "$work/share-$mode.err" &&
    grep -Eq "$outcome" "$work/share-$mode.err" &&
    [[ -z $(find "$XDG_RUNTIME_DIR" -name share-string -print -quit) ]]
}

# Stops the share manager and checks it left no private folder behind.
stop_share_manager() {
  kill -TERM "$launcher_pid"
  wait "$launcher_pid" || fail 'share manager did not stop normally'
  launcher_pid=''
  [[ -z $(find "$XDG_RUNTIME_DIR" -mindepth 1 -print -quit) ]] || fail 'share manager left a private folder'
}

printf 'untouched' >"$work/share-in"
share_input="$work/share-in"$'\n'
# The add runs after the banner against the launcher's own management address, with the file moved
# into its private folder; the add prints its own outcome, whatever it is, and Dotcore keeps
# serving.
share_add_fixture=${DOTCORE_PACKAGE_SHARE_ADD_LAUNCHER:?share add fixture is required}
for outcome in 'added:Added' 'already:Already added as friend-model' 'not-ready:Added, not ready yet'; do
  mode=${outcome%%:*}
  start_share_manager "$share_add_fixture" "$mode"
  wait_until "$work/share-$mode.err" "the add of the $mode run did not finish" \
    share_add_ended "$mode" "^${outcome#*:}\$"
  [[ "$(cat "$share_dir/args")" == "model share add --share-string-file $(cat "$share_dir/path") --manager 127.0.0.1:$management --timeout 2m" ]] ||
    fail "$mode add arguments: $(cat "$share_dir/args")"
  [[ "$(cat "$share_dir/path")" == "$XDG_RUNTIME_DIR"/dotcore.*/share-string ]] || fail "$mode add file path: $(cat "$share_dir/path")"
  [[ "$(cat "$share_dir/content")" == "$share_secret" && "$(cat "$share_dir/mode")" == 600 ]] ||
    fail "$mode add file content or mode: $(cat "$share_dir/content") $(cat "$share_dir/mode")"
  [[ ! -e "$share_input" ]] || fail "$mode run left the original share file"
  [[ $(cat "$work/share-in") == untouched ]] || fail "$mode run changed the neighboring file"
  banner=$(grep -nF 'Dotcore is running' "$work/share-$mode.err")
  announcement=$(grep -n '^dotcore: adding the shared model$' "$work/share-$mode.err")
  (( ${banner%%:*} < ${announcement%%:*} )) || fail "$mode run added before the banner"
  curl -fs --max-time 5 "http://127.0.0.1:$public/" >/dev/null || fail "$mode run stopped serving after the add"
  ! grep -Fq "$share_secret" "$work/share-$mode.out" "$work/share-$mode.err" || fail "$mode run printed the share string"
  # The launcher announces the add and adds no outcome line of its own.
  [[ "$(grep '^dotcore: .*shared model' "$work/share-$mode.err")" == 'dotcore: adding the shared model' ]] ||
    fail "$mode run launcher lines: $(grep '^dotcore: ' "$work/share-$mode.err")"
  stop_share_manager
done

# A failed add (here a malformed share string through the real command) reports itself and leaves
# Dotcore serving.
start_share_manager "$launcher" malformed
wait_until "$work/share-malformed.err" 'the add of the malformed run did not finish' \
  share_add_ended malformed "^the friend's model was not added"
[[ ! -e "$share_input" ]] || fail 'failed add left the original share file'
curl -fs --max-time 5 "http://127.0.0.1:$public/" >/dev/null || fail 'failed add stopped Dotcore'
! grep -Fq "$share_secret" "$work/share-malformed.out" "$work/share-malformed.err" || fail 'failed add printed the share string'
stop_share_manager

# A TERM during the add stops the launcher, the add and everything it holds, and leaves no file.
share_add_started() {
  [[ -s "$share_dir/pid" ]] && grep -Fq 'Dotcore is running' "$work/share-hang.err"
}
start_share_manager "$share_add_fixture" hang
wait_until "$work/share-hang.err" 'the add never started' share_add_started
add_command_pid=$(cat "$share_dir/pid")
kill -0 "$add_command_pid" || fail 'the add is not running'
stop_share_manager
! kill -0 "$add_command_pid" 2>/dev/null || fail 'the add survived the launcher'
[[ ! -e "$share_input" ]] || fail 'interrupted add left the original share file'

# Open access is the setup default. Explicit protection needs a password.
port_site="$work/open-site"
if env -u DOTCORE_PRIVATE_ADDR -u DOTCORE_MANAGEMENT_ADDR -u DOTCORE_INFERENCE_ADDR \
  "$dotc" site init --non-interactive --site-dir "$port_site" --host 127.0.0.1 \
  --auth --inference simulated --applications simulated >"$work/protected-init.out" 2>"$work/protected-init.err"; then
  fail 'protected non-interactive setup accepted a missing password'
fi
env -u DOTCORE_PRIVATE_ADDR -u DOTCORE_MANAGEMENT_ADDR -u DOTCORE_INFERENCE_ADDR \
  "$dotc" site init --non-interactive --site-dir "$port_site" --host 127.0.0.1 \
  --inference simulated:gb10 --applications simulated >"$work/open-init.out" 2>"$work/open-init.err" ||
  fail "open site init failed: $(cat "$work/open-init.err")"
if "$launcher" --auth --site-dir "$port_site" >"$work/auth.out" 2>"$work/auth.err"; then
  fail 'launcher accepted an open site with --auth'
fi
grep -Fq 'dotc site administrator' "$work/auth.err" || fail 'missing open site remedy'
# The console uses the listener's canonical name, or the node host for a wildcard listener.
export DOTCORE_PROXY_ORIGINS=https://console.example.org
for inference_address in 'LocalHost.' 0.0.0.0; do
  case "$inference_address" in
    LocalHost.) console_host=localhost ;;
    0.0.0.0) console_host=127.0.0.1 ;;
  esac
  start_port_manager inherited keep open "$inference_address"
  assert_banner "$work/port-inherited.err" "$console_host" "$port_public"
  console_authority="$console_host:$port_public"
  list_models_anonymously "$port_public" https://console.example.org console.example.org >"$work/proxy-response" ||
    fail 'proxied management request failed'
  if [[ -n ${DOTCORE_PROXY_ORIGINS:-} ]]; then
    tr -d '\r' <"$work/proxy-response" | grep -aqiE 'grpc-status: ?0' ||
      fail 'configured proxy could not manage the site'
    # The next start uses the same site without the proxy declaration.
    unset DOTCORE_PROXY_ORIGINS
  else
    tr -d '\r' <"$work/proxy-response" | grep -aqiE '^dotcore-address-refused: true$' ||
      fail 'removing the proxy did not report an address refusal'
  fi
  curl -fsS --max-time 5 -H 'Host: console.example.org' -H 'Origin: https://other.example.org' \
    "http://127.0.0.1:$port_public/v1/models" >"$work/proxy-models" ||
    fail 'inference must work independently of the console proxy setting'
  assert_empty_model_list "$work/proxy-models"
  for authority in "$console_authority" "$console_host:$port_inference"; do
    curl -fsS --max-time 5 -H "Host: $authority" \
      "http://127.0.0.1:${authority##*:}/v1/models" >"$work/open-models" ||
      fail "open inference refused an anonymous call for $authority"
    assert_empty_model_list "$work/open-models"
    assert_inference_refused "$authority" not-a-valid-key
  done
  for authority in "$console_authority" "127.0.0.1:$port_management"; do
    list_models_anonymously "${authority##*:}" '' "$authority" >"$work/open-response" ||
      fail "open management request failed for $authority"
    tr -d '\r' <"$work/open-response" | grep -aqiE 'grpc-status: ?0' ||
      fail "open management refused an anonymous call for $authority (inference host $inference_address): $(python3 -c 'import sys; print(repr(open(sys.argv[1], "rb").read()[-200:]))' "$work/open-response")"
  done
  list_models_anonymously "$port_public" "http://$console_authority" "$console_authority" >"$work/open-response" ||
    fail 'browser-origin management request failed'
  tr -d '\r' <"$work/open-response" | grep -aqiE 'grpc-status: ?0' ||
    fail "open management refused the packaged console origin http://$console_authority"
  list_models_anonymously "$port_public" 'http://foreign.example:1234' "$console_authority" >"$work/foreign-response" ||
    fail 'foreign-origin management request failed'
  tr -d '\r' <"$work/foreign-response" | grep -aqiE '^grpc-status: ?7$' ||
    fail 'open management accepted a foreign browser origin'
  kill -TERM "$launcher_pid"
  wait "$launcher_pid" || fail 'open manager did not stop normally'
  launcher_pid=''
done
"$dotc" site administrator --site-dir "$port_site" --administrator-password-stdin <<<"$administrator_password" \
  >"$work/administrator.out" 2>"$work/administrator.err" || fail "administrator setup failed: $(cat "$work/administrator.err")"
start_port_manager inherited keep routes
for port in "$port_public" "$port_management"; do
  list_models_anonymously "$port" | tr -d '\r' | grep -aqiE '^grpc-status: ?16$' ||
    fail "management on port $port remained open after administrator setup"
  list_models "$port" "$port_site" | grep -aqE 'grpc-status: ?0' ||
    fail "management on port $port refused the local credential"
done

# Exercise both inference paths with the same pair of simulated routes.
deploy_fixture() {
  "$dotc" model deploy fixture-model --yes --wait --timeout 30s --site-dir "$port_site" \
    --manager "127.0.0.1:$port_management" --route "$@" >"$work/deploy.out" 2>"$work/deploy.err" ||
    fail "simulated deployment failed: $(cat "$work/deploy.err")"
}
deploy_fixture private
deploy_fixture public --allow-anonymous
for port in "$port_public" "$port_inference"; do
  curl -fsS --max-time 5 "http://127.0.0.1:$port/v1/models" >"$work/discovery" ||
    fail "anonymous discovery failed on $port"
  python3 -c 'import json,sys; assert [item["id"] for item in json.load(sys.stdin)["data"]] == ["public"]' <"$work/discovery" ||
    fail "anonymous discovery did not return only the open route on $port"
  for route in private public; do
    expected=401
    if [[ "$route" == public ]]; then expected=200; fi
    status=$(curl -sS --max-time 10 -o /dev/null -w '%{http_code}' -H 'Content-Type: application/json' \
      --data "{\"model\":\"$route\",\"messages\":[{\"role\":\"user\",\"content\":\"hello\"}]}" \
      "http://127.0.0.1:$port/v1/chat/completions")
    [[ "$status" == "$expected" ]] || fail "$route on $port returned $status instead of $expected"
  done
  curl -fsS --max-time 10 -H 'Host: lab.example.org:8080' -H 'Origin: https://other.example.org' \
    --json '{"model":"public","stream":true,"messages":[{"role":"user","content":"hello"}]}' \
    "http://127.0.0.1:$port/v1/chat/completions" >"$work/stream" ||
    fail "streaming through an unregistered address failed on $port"
  grep -Fqx 'data: [DONE]' "$work/stream" || fail "incomplete inference stream on $port"
done
kill -TERM "$launcher_pid"
wait "$launcher_pid" || fail 'protected manager did not stop normally'
launcher_pid=''
