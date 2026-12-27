#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

set -uo pipefail

request_tries=60
request_retry_delay_sec=10
host_deploy_retries=3
host_retry_delay_sec=30
no_retry_exit_status=3

# NixOS moves /run/current-system before an activation ends. This file marks an activation to repeat.
activation_incomplete_file="${STATE_DIRECTORY}/activation-incomplete"

declare -A waiting_targets=()
failed_targets=()

die() {
  echo "Error: $1" >&2
  exit "${2:-1}"
}

record_deploy_failure() {
  echo "Error: $2" >&2
  failed_targets+=("$1")
  unset 'waiting_targets[$1]'
}

fetch_latest_build() {
  local attribute="$1" try body status

  for (( try = 1; try <= request_tries; try++ )); do
    if body=$(curl --silent --show-error --max-time 30 --proto "=${GRADIENT_API_URL%%:*}" --get \
      --header @<(printf 'Authorization: Bearer %s\n' "$API_KEY") \
      --data-urlencode "branch=${GRADIENT_DEPLOY_BRANCH}" \
      --data-urlencode "attribute=${attribute}" \
      --write-out '\n%{http_code}' \
      "${GRADIENT_API_URL}/tasks/${GRADIENT_TASK}/deployable-builds"); then
      status=${body##*$'\n'}
      body=${body%$'\n'*}
      case "$status" in
        200)
          jq --exit-status --compact-output '.message | select(has("newest") and has("deployable"))' \
            <<< "$body" && return
          ;;
        408 | 429 | 5??) ;;
        *)
          die "the server answered with HTTP status ${status}: $(jq -r '.message' <<< "$body" 2>/dev/null)"
          ;;
      esac
      echo "Error: no usable answer from the server, HTTP status ${status}" >&2
    fi
    (( try == request_tries )) || sleep "$request_retry_delay_sec"
  done
  die "no answer from ${GRADIENT_API_URL} after ${request_tries} tries"
}

runner_is_current() {
  local vm_dir="${GRADIENT_MICROVM_STATE_DIR}/$1"
  [[ "$(readlink -f "${vm_dir}/current")" == "$(readlink -f "${vm_dir}/booted")" ]] \
    && systemctl is-active --quiet "microvm@$1.service"
}

current_store_path() {
  if [[ "$1" == system ]]; then
    [[ -e "$activation_incomplete_file" ]] || readlink -f /run/current-system
  elif runner_is_current "${1#microvm }"; then
    readlink -f "${GRADIENT_MICROVM_STATE_DIR}/${1#microvm }/current"
  fi
}

install_host_system() {
  local path="$1"

  nix-store --realise "$path" --add-root "${STATE_DIRECTORY}/system" > /dev/null \
    || die "cannot fetch $path from a substituter"
  [[ -x "${path}/bin/switch-to-configuration" ]] \
    || die "$path has no executable bin/switch-to-configuration" "$no_retry_exit_status"
  nix-env -p /nix/var/nix/profiles/system --set "$path" || die "cannot set the profile to $path"
  touch "$activation_incomplete_file" || die "cannot write $activation_incomplete_file"
  "$path/bin/switch-to-configuration" switch || die "switching to $path failed"
  rm -f "$activation_incomplete_file"
}

deploy_microvm() {
  local name="$1" runner="$2"
  local vm_dir="${GRADIENT_MICROVM_STATE_DIR}/${name}"
  local gcroot_dir="/nix/var/nix/gcroots/microvm"

  nix-store --realise "$runner" --add-root "${vm_dir}/.next" > /dev/null \
    || die "cannot fetch $runner from a substituter"
  [[ -x "${runner}/bin/microvm-run" ]] \
    || die "MicroVM runner $runner has no executable bin/microvm-run" "$no_retry_exit_status"

  if runner_is_current "$name"; then
    if ln -sfnT "$(readlink -f "${vm_dir}/current")" "${vm_dir}/old"; then
      ln -sfnT "${vm_dir}/old" "${gcroot_dir}/old-${name}"
    else
      die "cannot preserve the previous runner of MicroVM $name"
    fi
  fi

  if ln -sfnT "${vm_dir}/current" "${gcroot_dir}/${name}"; then
    mv -Tf "${vm_dir}/.next" "${vm_dir}/current"
  else
    die "cannot activate MicroVM runner $runner"
  fi

  systemctl reset-failed "microvm@${name}.service" 2> /dev/null
  systemctl restart "microvm@${name}.service" \
    || die "restarting MicroVM ${name} failed, its last working runner is ${vm_dir}/old"
}

retry_deploy_command() {
  local retries="$1" delay="$2" retry status
  shift 2

  for (( retry = 0; ; retry++ )); do
    status=0
    ( "$@" ) < /dev/null || status=$?
    if (( status == 0 )); then return 0; fi
    if (( status == no_retry_exit_status || retry >= retries )); then return 1; fi
    echo "Retrying in ${delay}s (retry $(( retry + 1 )) of ${retries})"
    sleep "$delay"
  done
}

deploy_target() {
  local target="$1" attribute="${waiting_targets[$1]}"
  local answer running evaluation evaluation_status build_status newest deployable newer_run_in_progress

  answer=$(fetch_latest_build "$attribute") || exit 1
  {
    read -r evaluation
    read -r evaluation_status
    read -r build_status
    read -r newest
    read -r deployable
    read -r newer_run_in_progress
  } < <(jq -r '(.newest // {}) as $newest | $newest.evaluation, $newest.evaluation_status, $newest.build_status,
    $newest.store_path, .deployable.store_path, .newer_run_in_progress | . // ""' <<< "$answer")

  if [[ -z "$evaluation" ]]; then
    record_deploy_failure "$target" \
      "no evaluation of branch ${GRADIENT_DEPLOY_BRANCH} in task ${GRADIENT_TASK} covers ${attribute}"
    return
  fi

  running=$(current_store_path "$target")
  if [[ -n "$running" && "$newest" == "$running" ]]; then
    echo "${target} is up to date with ${running}"
    unset 'waiting_targets[$target]'
    return
  fi

  if [[ -n "$deployable" && "$deployable" != "$running" ]]; then
    if [[ ! "$deployable" =~ ^/nix/store/[0-9a-z]{32}-[0-9A-Za-z+._?=-]+$ ]]; then
      record_deploy_failure "$target" "the server returned ${deployable}, not a store path"
      return
    fi
    echo "Deploying ${deployable} to ${target}"
    if [[ "$target" == system ]]; then
      retry_deploy_command "$host_deploy_retries" "$host_retry_delay_sec" install_host_system "$deployable"
    else
      retry_deploy_command "$GRADIENT_MICROVM_DEPLOY_RETRIES" "$GRADIENT_MICROVM_RETRY_DELAY_SEC" \
        deploy_microvm "${target#microvm }" "$deployable"
    fi || {
      record_deploy_failure "$target" "deployment of ${deployable} to ${target} failed"
      return
    }
    echo "Deployment of ${deployable} to ${target} completed successfully"
  fi

  if [[ -n "$newer_run_in_progress" ]]; then
    if [[ "$GRADIENT_WAIT_FOR_BUILD" != 1 ]]; then
      echo "A newer build of ${target} is in progress, not waiting for it"
      unset 'waiting_targets[$target]'
    fi
  elif [[ -z "$build_status" ]]; then
    record_deploy_failure "$target" \
      "evaluation ${evaluation} finished with ${evaluation_status} and without ${attribute}"
  else
    if [[ "$newest" != "$deployable" ]]; then
      echo "The newest build ${newest} of ${target} finished with ${build_status}, nothing newer to deploy"
    fi
    unset 'waiting_targets[$target]'
  fi
}

API_KEY=$(< "$GRADIENT_API_KEY") || die "cannot read API key credential ${GRADIENT_API_KEY}"

targets=()
while IFS=$'\t' read -r target attribute; do
  targets+=("$target")
  waiting_targets[$target]=$attribute
  [[ "$target" == system ]] && continue

  vm_dir="${GRADIENT_MICROVM_STATE_DIR}/${target#microvm }"
  if [[ -e "${vm_dir}/toplevel" || -L "${vm_dir}/toplevel" ]]; then
    record_deploy_failure "$target" "${target} belongs to the host configuration, deploy the host instead"
  elif [[ ! -d "$vm_dir" ]]; then
    record_deploy_failure "$target" "${target} has no state directory ${vm_dir}"
  fi
done < <(jq -r '.[] | "\(.target)\t\(.attribute)"' <<< "$DEPLOY_TARGETS")

while true; do
  for target in "${targets[@]}"; do
    if [[ -v "waiting_targets[$target]" ]]; then deploy_target "$target"; fi
  done
  (( ${#waiting_targets[@]} )) || break
  echo "Waiting for a newer build of: $(printf '%s, ' "${!waiting_targets[@]}" | sed 's/, $//')"
  sleep "$GRADIENT_POLL_INTERVAL_SEC"
done

if (( ${#failed_targets[@]} )); then
  die "not deployed: $(printf '%s, ' "${failed_targets[@]}" | sed 's/, $//')"
fi
