# Sourced by the site and cluster recipes; not executed on its own, so it carries no shebang.
#
# Recipes take a node's inference and applications choices as comma-separated words, such as
# `docker,simulated`, while dotc takes one flag per value.

# Let dotc guide setup unless both workload choices were supplied. Reject a missing
# terminal before reset can remove the site.
site_setup_flags() {
  local auth="$3"
  if [[ "$auth" == --auth ]] && ! { test -t 0 && test -t 2; }; then
    echo '--auth requires a terminal to set the administrator password' >&2
    return 2
  fi
  if [ -n "$1" ] && [ -n "$2" ]; then
    site_choice_flags "$1" "$2"
    setup_flags=("${choice_flags[@]}")
    if [[ "$auth" == --no-auth ]]; then
      setup_flags+=(--non-interactive)
    fi
    setup_flags+=(${native_flags[@]+"${native_flags[@]}"})
  elif [ -n "$1" ] || [ -n "$2" ]; then
    echo 'pass both inference and applications, or neither to be asked' >&2
    return 2
  elif test -t 0 && test -t 2; then
    setup_flags=(--interactive)
  else
    echo 'pass both inference and applications, or run in a terminal to be asked' >&2
    return 2
  fi
  setup_flags+=("$auth")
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
