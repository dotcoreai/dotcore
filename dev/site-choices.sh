# Sourced by the site and cluster recipes; not executed on its own, so it carries no shebang.
#
# Recipes take a node's inference and applications choices as comma-separated words, such as
# `docker,simulated`, while dotc takes one flag per value.

# Collects workload choices before calling dotc with explicit configuration, including the native
# workload lifetime when apple is selected. An interrupted prompt must not reach a reset.
site_prompt_choice_flags() {
  local inference applications lifetime
  if ! { test -t 0 && test -t 2; }; then
    echo 'pass both inference and applications, or run in a terminal to be asked' >&2
    return 2
  fi

  read -r -p 'Inference (simulated[:hardware], nvidia, apple, none; comma-separated): ' inference || return 130
  read -r -p 'Applications (simulated, docker, none; comma-separated): ' applications || return 130
  if [ -z "${inference//[ ,]/}" ] || [ -z "${applications//[ ,]/}" ]; then
    echo 'choose both inference and applications; use none to skip either' >&2
    return 2
  fi
  site_choice_flags "$inference" "$applications"
  if [ -n "${native_flags[0]:-}" ]; then
    read -r -p 'Native workloads (persistent or ephemeral) [persistent]: ' lifetime || return 130
    lifetime="${lifetime:-persistent}"
    case "$lifetime" in
      persistent|ephemeral) native_flags=(--native-workload-lifetime "$lifetime") ;;
      *) echo 'native workload lifetime must be persistent or ephemeral' >&2; return 2 ;;
    esac
  fi
}

# Sets `choice_flags` to one --inference flag per inference choice and one --applications flag per
# applications choice, ignoring spaces and empty entries, and `native_flags` to an ephemeral native
# workload lifetime when apple is among the inference choices, so native workloads stop with the
# development server. An inference choice such as `simulated:rtx-5090` passes through as is.
site_choice_flags() {
  local inference="${1// /}" applications="${2// /}" value values
  choice_flags=()
  native_flags=()
  IFS=, read -ra values <<< "$inference"
  for value in "${values[@]}"; do
    if [ -n "$value" ]; then choice_flags+=(--inference "$value"); fi
  done
  IFS=, read -ra values <<< "$applications"
  for value in "${values[@]}"; do
    if [ -n "$value" ]; then choice_flags+=(--applications "$value"); fi
  done
  case ",$inference," in
    *,apple,*) native_flags=(--native-workload-lifetime ephemeral) ;;
  esac
}
