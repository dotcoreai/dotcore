#!/bin/sh
# Dotcore installer: takes a Linux or macOS host from no Dotcore to a running node. It checks
# Docker and Nix, adds Dotcore to the user's Nix profile, then tells you how to start it, or joins
# an existing site when given a join token. Given a share string, it adds the model a friend shared
# once Dotcore runs, and skips the install when the installed Dotcore can already add it. Its
# `uninstall` command removes Dotcore again, asking before it deletes any data.
#
# Run it piped from curl, or by path to install from a Dotcore checkout.
# `install.sh --help` lists the commands and options.

set -eu

DEFAULT_FLAKE_REF="github:dotcoreai/dotcore"
DETERMINATE_INSTALL_URL="https://install.determinate.systems/nix"
DETERMINATE_DOCS_URL="https://docs.determinate.systems/determinate-nix/"
DOCKER_DESKTOP_URL="https://docs.docker.com/desktop/setup/install/mac-install/"
NIX_UNINSTALL_DOCS_URL="https://nix.dev/manual/nix/stable/installation/uninstall.html"
NIX_DAEMON_PROFILE="/nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh"
DEFAULT_DOCKER_SOCKET="/var/run/docker.sock"
DEFAULT_DOCKER_ENDPOINT="unix://$DEFAULT_DOCKER_SOCKET"
START_COUNTDOWN_SECONDS=2
SHARE_ADD_TIMEOUT=2m
DEFAULT_MANAGEMENT_ADDR="127.0.0.1:50051"

# Runs the requested command after the checks both share.
main() {
  detect_colors
  parse_options "$@"
  set_cleanup_traps

  check_terminal
  check_development_environment

  case "$command" in
    install) run_install ;;
    uninstall) run_uninstall ;;
  esac
}

# Installs Dotcore, one step after the other; each step stops the run on a failure it can't fix.
# The development environment's own Dotcore replaces the install when the user picks it. With a
# join token, it checks first that this machine can join, and ends by joining the site. With a
# share string, it checks first that this machine can add it, skips the install when the installed
# Dotcore can, and ends by adding the shared model. Sets `installed_this_run` when it changed the
# Nix profile, which `add_share` reads.
run_install() {
  if [ -n "$join_token" ]; then
    step "Checking this machine can join a site"
    check_join_ready
  fi

  share_ready=false
  if [ -n "$share_string" ]; then
    step "Checking this machine can add a shared model"
    check_share_ready
  fi

  installed_this_run=false
  if ! "$share_ready"; then
    step "Checking Docker"
    check_docker

    step "Checking Nix"
    ensure_nix

    if "$use_dev_tools"; then
      step "Using the development environment's Dotcore"
      check_development_tools
    else
      step "Choosing the install source"
      select_source

      step "Looking for an existing install"
      detect_existing_install

      step "Installing Dotcore"
      install_profile
      installed_this_run=true
    fi
  fi

  if [ -n "$join_token" ]; then
    step "Joining the site"
    join_site
  elif [ -n "$share_string" ]; then
    step "Adding the shared model"
    add_share
  else
    step "Next steps"
    print_next_steps
    offer_start
  fi
}

# Removes Dotcore: its runtime resources and site folder, its cache folder, and its Nix profile
# entry, asking before each deletion. Docker images, the Nix store and Nix itself stay.
run_uninstall() {
  step "Looking for Dotcore"
  if ! find_installation; then
    info "Dotcore isn't installed here. Nothing to do."
    return 0
  fi
  check_dotcore_stopped

  ask_yes_no "Uninstall Dotcore? It asks before deleting your site and downloads." no || exit 0

  remove_installation

  step "Left on this host"
  print_leftovers
}

usage() {
  cat <<EOF
Usage: install.sh [--flake-ref <ref>] [--join <token> | --add-share <share string>]
       install.sh uninstall

Commands:
  (none)             Install or update Dotcore in your Nix profile, then explain how
                     to start it.
  uninstall          Remove Dotcore from this host, asking before deleting your site and
                     downloads.

Options:
  --flake-ref <ref>  Flake to install. Default: the Dotcore checkout holding this script, else
                     $DEFAULT_FLAKE_REF.
                     Variable: DOTCORE_INSTALL_FLAKE_REF
  --join <token>     After installing, join this machine to a site and start it. The token
                     comes from the console's Add machine or 'dotc node add' on the manager.
  --add-share <share string>
                     Install Dotcore if needed, start it, and add the model a friend shared
                     with you. The friend's share dialog gives the whole command.
  -h, --help         Show this help.

The installer asks before every choice, so it needs a terminal.
EOF
}

parse_options() {
  command=install
  flake_ref="${DOTCORE_INSTALL_FLAKE_REF:-}"
  join_token=""
  share_string=""
  share_file=""

  while [ $# -gt 0 ]; do
    case "$1" in
      uninstall)
        command=uninstall
        shift
        ;;
      --join)
        [ $# -ge 2 ] && [ -n "$2" ] || fail "--join needs the join token from the console's Add machine or 'dotc node add'."
        join_token="$2"
        shift 2
        ;;
      --join=*)
        join_token="${1#--join=}"
        [ -n "$join_token" ] || fail "--join needs the join token from the console's Add machine or 'dotc node add'."
        shift
        ;;
      --add-share)
        [ $# -ge 2 ] && [ -n "$2" ] || fail "--add-share needs the share string your friend sent."
        share_string="$2"
        shift 2
        ;;
      --add-share=*)
        share_string="${1#--add-share=}"
        [ -n "$share_string" ] || fail "--add-share needs the share string your friend sent."
        shift
        ;;
      --flake-ref)
        [ $# -ge 2 ] && [ -n "$2" ] || fail "--flake-ref needs a flake reference."
        flake_ref="$2"
        shift 2
        ;;
      --flake-ref=*)
        flake_ref="${1#--flake-ref=}"
        [ -n "$flake_ref" ] || fail "--flake-ref needs a flake reference."
        shift
        ;;
      -h | --help)
        usage
        exit 0
        ;;
      *)
        usage >&2
        fail "Unknown option: $1"
        ;;
    esac
  done

  if [ -n "$join_token" ]; then
    [ "$command" = uninstall ] && fail "--join installs and joins; it doesn't go with uninstall."
    [ -n "$share_string" ] && fail "--join and --add-share don't go together: a joined machine's shared models are added on its site's manager."
    # Only the token kind is checked, not its version, so later token versions need no installer
    # change; dotc reads the rest.
    case "$join_token" in
      dcjoin*) ;;
      *) fail "The --join value isn't a join token. Copy the whole command again from the console's Add machine or 'dotc node add'." ;;
    esac
  fi

  if [ -n "$share_string" ]; then
    [ "$command" = uninstall ] && fail "--add-share installs and adds a shared model; it doesn't go with uninstall."
    # The value is a secret: errors never print it back.
    case "$share_string" in
      dcshare1.*) ;;
      *) fail "The --add-share value isn't a share string. Copy the whole command again from your friend." ;;
    esac
  fi
  return 0
}

# Handles the Dotcore development environment when it is active: its settings would point the run,
# and the started node, at a development site instead of the user's own. An install can use the
# environment's own `dotc` and `dotcore` instead of installing; `use_dev_tools` is set when the
# user picks that. Dotcore settings the user sets on purpose, and other direnv or Nix shell
# environments, don't count.
check_development_environment() {
  use_dev_tools=false

  # Only the development workspace environment sets this variable; Dotcore itself never reads it.
  [ -z "${DOTCORE_DEV_INDEX+x}" ] && return 0

  warn "The Dotcore development environment is active. Its settings, such as its site folder and"
  warn "ports, apply to this run and to Dotcore once it starts."

  if [ "$command" = install ] && command -v dotc >/dev/null 2>&1 && command -v dotcore >/dev/null 2>&1; then
    choice=$(ask_choice "Dotcore's development tools are on your PATH. What do you want to do?" use-dev \
      "use-dev:Use this environment's dotc and dotcore, and install nothing" \
      "install:Install Dotcore into your Nix profile anyway, with the development settings" \
      "stop:Stop, to run from a clean shell")
    case "$choice" in
      use-dev)
        use_dev_tools=true
        return 0
        ;;
      install) return 0 ;;
    esac
  else
    ask_yes_no "Continue with the development environment's settings?" no && return 0
  fi

  hint "To run it from a clean shell:"
  hint "  1. Leave the Dotcore checkout folder (for example 'cd ~') so direnv unloads it, or exit"
  hint "     the Nix development shell."
  hint "  2. Run the same installer command again. For a local checkout, use its absolute path."
  exit 1
}

check_terminal() {
  if ! (: </dev/tty) 2>/dev/null; then
    fail "The installer asks questions, so it needs a terminal. Run it from an interactive shell."
  fi
}

# Fails before anything is installed when a join can't work here: Dotcore runs, or the site folder
# holds anything but a joined node's folder, which joins again. dotc node join stays the authority
# on the folder; this check only saves a long install that would end in its refusal.
check_join_ready() {
  check_dotcore_stopped
  find_dotc
  locate_site

  if [ -e "$site_dir" ] || [ -L "$site_dir" ]; then
    if [ "$site_role" != joined-node ]; then
      error "This machine has its own site at $site_dir, so it can't join another one."
      hint "To join, uninstall Dotcore first and delete its site: run the installer with 'uninstall'."
      exit 1
    fi
    info "The node folder at $site_dir joins its site again."
  fi
  success "This machine can join a site."
}

# Refuses a joined node before anything changes, since its site's manager adds shared models, then
# checks whether the installed Dotcore can add one. Sets `share_ready` through
# `probe_share_support`, so the run skips the Docker and Nix checks and the install when it can.
check_share_ready() {
  probe_share_support
  locate_site

  if [ "$site_role" = joined-node ]; then
    error "This machine is a node of another site, so it can't add a shared model itself."
    hint "Add it from that site's console instead: Models > Catalog, then Add from a friend."
    exit 1
  fi

  if "$share_ready"; then
    success "The installed Dotcore can add the shared model, so nothing needs installing."
  else
    info "Dotcore needs installing or updating first."
  fi
}

# Checks Docker reachability. A supported Apple Silicon Mac can continue without Docker: native
# models work and only apps need the daemon, so unreachable Docker asks before continuing instead
# of failing. Everywhere else, Docker is a required prerequisite and fails before anything is
# installed.
check_docker() {
  if [ "$(uname -s)" = Darwin ] && [ "$(uname -m)" = arm64 ]; then
    check_docker_macos
    return
  fi
  check_docker_required
}

# Probes the local Docker socket with a bounded read-only request, without the Docker CLI, so a
# missing or differently-pointed CLI doesn't block a reachable daemon. The probe bypasses proxies
# and user curl configuration.
check_docker_macos() {
  socket=$(docker_socket_path)
  if docker_socket_reachable "$socket"; then
    success "Docker is reachable at $socket."
    return 0
  fi
  hint "Install Docker Desktop: $DOCKER_DESKTOP_URL"
  hint "In its Settings > Advanced, allow the default Docker socket: Dotcore uses $socket."
  hint "Apps already set up on this Mac stay unavailable until Docker Desktop runs."
  if ask_yes_no "Docker isn't reachable. You can still run models on this Mac, but apps need Docker Desktop. Continue without Docker?" no; then
    info "Continuing without Docker. Apps can't be deployed until Docker works."
    return 0
  fi
  info "Stopped. Install Docker Desktop, then run the installer again."
  exit 0
}

# Checks that this user reaches the Docker daemon Dotcore will use, without sudo. Dotcore talks to
# DOCKER_HOST when it is a Unix socket, else to the system socket, never to a Docker context, so
# the check targets that same endpoint.
check_docker_required() {
  if ! command -v docker >/dev/null 2>&1; then
    error "Docker isn't installed. Dotcore runs models and apps in Docker."
    docker_install_remedy
    exit 1
  fi

  endpoint=$(docker_endpoint)

  if output=$(DOCKER_HOST="$endpoint" docker version --format '{{.Server.Version}}' 2>&1) && [ -n "$output" ]; then
    success "Docker $output is reachable at $endpoint."
    return 0
  fi

  case "$output" in
    *"permission denied"* | *"Permission denied"*)
      error "You can't use Docker without sudo: permission denied on $endpoint."
      docker_permission_remedy
      ;;
    *)
      error "Docker isn't reachable at $endpoint:"
      printf '  %s\n' "$output" >&2
      docker_daemon_remedy
      ;;
  esac
  exit 1
}

# Finds Nix, or installs it with the Determinate installer when the user agrees, then checks that
# flakes work.
ensure_nix() {
  if ! command -v nix >/dev/null 2>&1 && [ -r "$NIX_DAEMON_PROFILE" ]; then
    load_nix_profile
  fi

  if ! command -v nix >/dev/null 2>&1; then
    info "Nix isn't installed. Dotcore needs it to install and to build what it runs."
    choice=$(ask_choice "How do you want to get Nix?" manual \
      "auto:Install it now with the Determinate Nix installer (asks for sudo)" \
      "manual:Show how to install it myself, then stop" \
      "stop:Stop now")

    case "$choice" in
      auto) install_nix ;;
      manual)
        info "Install Nix by following $DETERMINATE_DOCS_URL"
        info "Then run the installer again."
        exit 0
        ;;
      stop) exit 0 ;;
    esac
  fi

  if ! nix eval --expr 1 >/dev/null 2>&1; then
    error "Nix is installed, but flakes and the nix command aren't enabled."
    cat >&2 <<EOF
Add this line to ~/.config/nix/nix.conf, then run the installer again:
  experimental-features = nix-command flakes
EOF
    exit 1
  fi

  success "$(nix --version) is ready."
}

install_nix() {
  command -v curl >/dev/null 2>&1 || fail "curl is needed to download the Nix installer. Install curl, then run the installer again."

  # sudo reads the password from the terminal itself; stdin stays the downloaded installer.
  info "Running the Determinate Nix installer. It asks for your password to use sudo."
  if ! curl -fsSL "$DETERMINATE_INSTALL_URL" | sh -s -- install --no-confirm; then
    fail "The Nix install failed. See its output above, or install Nix by following $DETERMINATE_DOCS_URL"
  fi

  [ -r "$NIX_DAEMON_PROFILE" ] || fail "Nix was installed, but $NIX_DAEMON_PROFILE is missing. Open a new terminal and run the installer again."
  load_nix_profile
  command -v nix >/dev/null 2>&1 || fail "Nix was installed, but isn't on PATH yet. Open a new terminal and run the installer again."
}

# Picks the flake to install: an explicit reference, else the checkout holding this script, else
# the Dotcore repository. A checkout install reads the local repository, so it needs no GitHub
# access.
select_source() {
  if [ -n "$flake_ref" ]; then
    info "Installing from $flake_ref, as requested."
  elif checkout_root=$(find_checkout_root); then
    flake_ref="git+file://$checkout_root"
    info "Installing from the Dotcore checkout at $checkout_root, which holds this installer."
    warn "Commit your changes first: an install from uncommitted changes can't deploy models or apps."
    return 0
  else
    flake_ref="$DEFAULT_FLAKE_REF"
    info "Installing from $flake_ref."
  fi

  if ! nix flake metadata "$flake_ref" >/dev/null 2>&1; then
    error "Can't read the install source: $flake_ref."
    hint "Check the connection and flake reference, then run the installer again."
    hint "For details, run 'nix flake metadata' with the same reference."
    exit 1
  fi
}

# Looks for Dotcore already on this host and asks whether to update it, remove it and install it
# again, or stop. Sets `profile_entry` and `profile_entry_url` when the Nix profile holds Dotcore
# and the install keeps it.
detect_existing_install() {
  profile_entry=""
  profile_entry_url=""
  found=false

  entry=$(find_profile_entry)
  if [ -n "$entry" ]; then
    profile_entry=$(printf '%s\n' "$entry" | cut -f1)
    profile_entry_url=$(printf '%s\n' "$entry" | cut -f2)
    info "Your Nix profile has Dotcore as '$profile_entry', from $profile_entry_url."
    found=true
  fi

  for command in dotcore dotc; do
    if path=$(command -v "$command" 2>/dev/null); then
      info "'$command' is on your PATH at $path."
      found=true
    fi
  done

  site_dir=$(default_site_dir)
  if [ -d "$site_dir" ]; then
    info "A Dotcore site exists at $site_dir. Installing keeps it."
    found=true
  fi

  if ! "$found"; then
    info "None found."
    return 0
  fi

  choice=$(ask_choice "Dotcore is already here. What do you want to do?" update \
    "update:Update Dotcore and keep your site" \
    "reinstall:Remove Dotcore, asking before deleting your site and downloads, then install it again" \
    "cancel:Stop without changing anything")
  case "$choice" in
    cancel) exit 0 ;;
    reinstall)
      step "Removing Dotcore"
      if find_installation; then
        check_dotcore_stopped
        remove_installation
      fi
      profile_entry=""
      profile_entry_url=""
      ;;
  esac
  return 0
}

# Adds Dotcore to the user's Nix profile, or updates the existing entry. An entry from another
# source is replaced, so the profile follows the chosen source. Sets `bundle` and
# `dotcore_command` to what it installed.
install_profile() {
  info "Nix builds Dotcore from source, which can take a while the first time."

  if [ -n "$profile_entry" ] && [ "$profile_entry_url" = "$flake_ref" ]; then
    nix profile upgrade "$profile_entry" || fail "Updating '$profile_entry' failed. See the Nix output above."
  else
    if [ -n "$profile_entry" ]; then
      info "Replacing '$profile_entry' from $profile_entry_url with $flake_ref."
      nix profile remove "$profile_entry" || fail "Removing '$profile_entry' failed. See the Nix output above."
    fi
    # `nix profile add` replaced `nix profile install` in Nix 2.30; older versions only know install.
    if nix profile add --help >/dev/null 2>&1; then
      nix profile add "$flake_ref" || fail "Adding $flake_ref to your Nix profile failed. See the Nix output above."
    else
      nix profile install "$flake_ref" || fail "Adding $flake_ref to your Nix profile failed. See the Nix output above."
    fi
  fi

  entry=$(find_profile_entry)
  [ -n "$entry" ] || fail "Dotcore isn't in your Nix profile after the install. Check 'nix profile list'."
  bundle=$(printf '%s\n' "$entry" | cut -f3)
  "$bundle/bin/dotc" --help >/dev/null 2>&1 || fail "The installed dotc doesn't run: $bundle/bin/dotc --help failed."
  dotcore_command="$bundle/bin/dotcore"

  success "Dotcore is installed: 'dotcore' and 'dotc' are in your Nix profile."
}

# Checks that the development environment's `dotc` runs, so the next steps start from working tools,
# and sets `dotcore_command` to its `dotcore`.
check_development_tools() {
  dotc --help >/dev/null 2>&1 || fail "The development environment's dotc doesn't run: dotc --help failed."
  dotcore_command=$(command -v dotcore)

  success "Using 'dotcore' and 'dotc' from the development environment. Nothing was installed."
}

# Tells the user how to continue: start this machine as a site manager, or add it to an existing
# site from its manager. A host with a site already set up only needs to start again.
print_next_steps() {
  if "$use_dev_tools"; then
    info "The development environment's settings apply to Dotcore."
  elif ! command -v dotcore >/dev/null 2>&1; then
    info "Open a new terminal first to have them on your PATH."
    printf '\n'
  fi

  if dotcore_running; then
    info "Dotcore is running and keeps its old version until you restart it."
    info "Stop it (Ctrl-C in its terminal), then run:"
    command_line "dotcore"
  elif [ -d "$(default_site_dir)" ]; then
    info "Your site is kept. Start Dotcore with:"
    command_line "dotcore"
  else
    info "To start this machine as the manager of a new site, run:"
    command_line "dotcore"
    info "To add this machine to an existing site instead:"
    info "  1. On the manager, run: $(style 1 '1;36' 'dotc node add')"
    info "  2. Run the 'dotc node join' command it prints, here. It starts Dotcore once joined."
  fi
}

# Starts the Dotcore `dotcore_command` names once a short countdown runs out, unless the user
# cancels it; the next steps stay on screen for a cancel. Nothing starts when Dotcore already runs,
# as it keeps its old version until restarted.
offer_start() {
  dotcore_running && return 0

  if countdown "Starting Dotcore" "$START_COUNTDOWN_SECONDS"; then
    printf '\n'
    exec_dotcore
  fi

  printf '\n'
  info "Not started. Run 'dotcore' when you are ready."
}

# Counts down `$2` seconds on the terminal, redrawing the line `$1 in Ns`. Enter ends it at once
# and succeeds; Escape cancels and fails. The terminal's settings are restored when it ends, and
# by the run's cleanup traps on a signal.
countdown() {
  title="$1"
  remaining="$2"
  saved_stty=$(stty -g </dev/tty)
  # `time 10` is tenths of a second: each read waits up to one second.
  stty -icanon -echo min 0 time 10 </dev/tty

  outcome=ready
  while [ "$remaining" -gt 0 ]; do
    printf '\r\033[K    %s in %ss %s' "$title" "$remaining" "$(style tty 36 '· enter start now · esc cancel')" >/dev/tty
    key=$(dd bs=1 count=1 </dev/tty 2>/dev/null | od -An -tx1 | tr -d ' \n')
    case "$key" in
      0a | 0d)
        outcome=go
        break
        ;;
      1b)
        outcome=cancel
        break
        ;;
    esac
    # A pass that returned early on a key press still counts as a second.
    remaining=$((remaining - 1))
  done

  stty "$saved_stty" </dev/tty
  saved_stty=""
  [ "$outcome" != cancel ]
}

# Hands this terminal over to dotc to join the site: the development environment's when the user
# picked it, else the one just installed. dotc asks its questions, waits for the operator's
# approval, then starts the node. Nothing of the installer runs after it, so the retry steps print
# first.
join_site() {
  info "dotc asks a few questions, then waits for the operator to approve this machine on the"
  info "manager. Dotcore starts once the machine joins."
  if "$use_dev_tools"; then
    info "If the join fails, run 'dotc node join' in this environment with the options it suggests:"
    info "the same token while it's valid, else a new command from the console's Add machine or"
    info "'dotc node add'."

    exec dotc node join --token "$join_token" </dev/tty
  fi

  info "If the join fails, open a new terminal to have 'dotc' on your PATH, then run 'dotc node join'"
  info "with the options it suggests: the same token while it's valid, else a new command from the"
  info "console's Add machine or 'dotc node add'."

  # dotc finds the packaged dotcore on PATH to start the node; an `env -i` shell may not export
  # PATH, so it is exported explicitly.
  PATH="$bundle/bin:$PATH"
  export PATH
  exec "$bundle/bin/dotc" node join --token "$join_token" </dev/tty
}

# Adds the shared model with the Dotcore found: to the running site right away, else by starting
# Dotcore with the share, which adds it once the site is up. A Dotcore that still can't add shares
# starts as usual, and the share is added from the console. A running Dotcore is never asked to add
# when this run changed the profile, since it doesn't run what was installed. Reads
# `installed_this_run` and `share_ready`; probes again only after an install.
add_share() {
  if "$installed_this_run"; then
    probe_share_support
  fi

  if ! "$share_ready"; then
    warn "This Dotcore version can't add a shared model during the install."
    info "Once it runs, add it in the console: Models > Catalog, then Add from a friend, and paste"
    info "the share string your friend sent."
    print_next_steps
    offer_start
    return 0
  fi

  locate_management_address
  if ! management_address_answers; then
    start_with_share
  elif "$installed_this_run" && [ -n "$profile_entry" ]; then
    error "Dotcore is running and keeps its old version until you restart it, so it can't add the shared model."
    hint "Stop it (Ctrl-C in its terminal) and start it again with 'dotcore'."
    hint "Then run the same installer command again to add the shared model."
    exit 1
  elif "$installed_this_run"; then
    error "Dotcore is installed, but another Dotcore already answers at its management address, so the new one can't start."
    hint "Stop the other one (Ctrl-C in its terminal), then run the same installer command again to"
    hint "start Dotcore and add the shared model."
    exit 1
  else
    # Only the client can verify the running manager supports repeat adds after an update.
    add_share_to_running
  fi
}

# Adds the shared model to the Dotcore that answers at `management_address`, then ends the run
# with the add's exit code. The add says itself how it went, so the installer adds nothing.
add_share_to_running() {
  write_share_file
  status=0
  "$dotc_command" model share add --share-string-file "$share_file" --manager "$management_address" \
    --timeout "$SHARE_ADD_TIMEOUT" </dev/tty || status=$?
  remove_share_file
  # `dotc model share add --help` documents what each exit code means.
  exit "$status"
}

# Starts Dotcore with the share once a short countdown runs out, unless the user cancels it.
# Dotcore asks its first-run questions, then adds the shared model once the site is up; it takes
# the share file over, so the file is written only right before the hand-over. Reads
# `installed_this_run` to show the next steps on a cancel after an install.
start_with_share() {
  info "Dotcore starts, then adds the shared model once your site is up."
  if countdown "Starting Dotcore and adding the model" "$START_COUNTDOWN_SECONDS"; then
    printf '\n'
    [ -x "$dotcore_command" ] || fail "Can't start Dotcore: $dotcore_command isn't an executable file."
    write_share_file
    exec_dotcore --add-share-file "$share_file"
  fi

  printf '\n'
  info "Not started. Run the same installer command again to start Dotcore and add the model."
  if "$installed_this_run"; then
    step "Next steps"
    print_next_steps
  fi
}

# Runs the Dotcore `dotcore_command` names in place of the installer, on the terminal, with the
# given arguments.
exec_dotcore() {
  # The found dotcore may not be on PATH yet, and an `env -i` shell may not export PATH.
  PATH="$(dirname "$dotcore_command"):$PATH"
  export PATH
  exec "$dotcore_command" "$@" </dev/tty
}

# Finds what Dotcore left on this host and reports it with folder sizes, so the user sees what
# large data is at stake. Fails when nothing is found. Sets `uninstall_entry`, `dotc_command`,
# `site_dir`, `site_role` and `cache_dir`; `dotc` reports the folders and role, else the defaults
# apply.
find_installation() {
  find_dotc
  locate_site

  found=false
  if [ -n "$uninstall_entry" ]; then
    info "Nix profile entry: '$uninstall_entry'"
    found=true
  fi
  if [ -d "$site_dir" ]; then
    info "Site folder ($site_role): $site_dir ($(folder_size "$site_dir"))"
    found=true
  fi
  if [ -d "$cache_dir" ]; then
    info "Downloads, such as model weights: $cache_dir ($(folder_size "$cache_dir"))"
    found=true
  fi
  "$found"
}

check_dotcore_stopped() {
  if dotcore_running; then
    fail "Dotcore is running. Stop it (Ctrl-C in its terminal), then run this again."
  fi
}

# Sets `dotc_command` to the installed dotc and `uninstall_entry` to its Nix profile entry; each
# is empty when not found. A dotc on PATH counts when the profile holds none.
find_dotc() {
  if ! command -v nix >/dev/null 2>&1 && [ -r "$NIX_DAEMON_PROFILE" ]; then
    load_nix_profile
  fi

  uninstall_entry=""
  dotc_command=""
  if command -v nix >/dev/null 2>&1; then
    entry=$(find_profile_entry)
    if [ -n "$entry" ]; then
      uninstall_entry=$(printf '%s\n' "$entry" | cut -f1)
      dotc_command="$(printf '%s\n' "$entry" | cut -f3)/bin/dotc"
    fi
  fi
  if [ -z "$dotc_command" ]; then
    dotc_command=$(command -v dotc 2>/dev/null || true)
  fi
}

# Sets `dotcore_command`, `dotc_command` and `share_ready`: the Dotcore `find_share_tools` finds,
# and whether it can add a shared model.
probe_share_support() {
  find_share_tools
  share_ready=false
  if dotcore_takes_share; then
    share_ready=true
  fi
}

# Sets `dotcore_command` and `dotc_command` to the Dotcore a start would run: the development
# environment's when the user picked it, else the Nix profile's, else the one on PATH. With the
# development environment active and not picked, only the profile counts, as the user chose to
# install. Each is empty when not found.
find_share_tools() {
  if "$use_dev_tools"; then
    dotcore_command=$(command -v dotcore 2>/dev/null || true)
    dotc_command=$(command -v dotc 2>/dev/null || true)
    return 0
  fi

  find_dotc
  dotcore_command=""
  if [ -n "$uninstall_entry" ]; then
    dotcore_command="$(dirname "$dotc_command")/dotcore"
  elif [ -z "${DOTCORE_DEV_INDEX+x}" ]; then
    dotcore_command=$(command -v dotcore 2>/dev/null || true)
  fi
}

# Succeeds when the found Dotcore can add a shared model: its help lists the share option. Older
# versions have no help and fail.
dotcore_takes_share() {
  [ -n "$dotcore_command" ] && [ -n "$dotc_command" ] || return 1
  # The launcher's package tests (nix/all-in-one/package.sh) assert its usage lists this option.
  usage_text=$("$dotcore_command" --help 2>/dev/null </dev/null) || return 1
  case "$usage_text" in
    *--add-share-file*) return 0 ;;
  esac
  return 1
}

# Writes the share string to a new file only this user can read, under the runtime folder when
# there is one. The cleanup traps delete it, unless Dotcore takes it over first.
write_share_file() {
  share_folder="${TMPDIR:-/tmp}"
  if [ -n "${XDG_RUNTIME_DIR:-}" ] && [ -d "$XDG_RUNTIME_DIR" ] && [ -w "$XDG_RUNTIME_DIR" ]; then
    share_folder="$XDG_RUNTIME_DIR"
  fi

  saved_umask=$(umask)
  umask 077
  share_file=$(mktemp "${share_folder%/}/dotcore-share.XXXXXX") || fail "Can't create a private file for the share string in $share_folder."
  # printf is a shell builtin, so the string never shows in a process's command line.
  printf '%s\n' "$share_string" >"$share_file"
  umask "$saved_umask"
}

# Deletes the share file, if the run wrote one.
remove_share_file() {
  [ -n "$share_file" ] || return 0
  rm -f "$share_file"
  share_file=""
}

# Restores what the run changed on every exit: the terminal a countdown set up, and the share file.
# Each signal exits through the EXIT trap, since dash skips it on a signal with no trap.
set_cleanup_traps() {
  saved_stty=""
  trap cleanup EXIT
  trap 'exit 129' HUP
  trap 'exit 130' INT
  trap 'exit 143' TERM
}

# Restores the terminal a countdown set up and deletes the share file, on every exit.
cleanup() {
  if [ -n "$saved_stty" ]; then
    stty "$saved_stty" </dev/tty 2>/dev/null || true
  fi
  remove_share_file
}

# Sets `site_dir`, `cache_dir` and `site_role` (`manager` or `joined-node`): the dotc that
# `find_dotc` found reports them, else the defaults apply and a node folder's manifest gives the
# role.
locate_site() {
  site_dir=$(default_site_dir)
  cache_dir="${XDG_CACHE_HOME:-$HOME/.cache}/dotcore"
  site_role=manager
  if [ -n "$dotc_command" ] && config=$("$dotc_command" --yaml config show 2>/dev/null); then
    site_dir=$(yaml_field "$config" siteDir)
    cache_dir=$(yaml_field "$config" cacheDir)
    site_role=$(yaml_field "$config" role)
  elif [ -f "$site_dir/worker.yaml" ]; then
    site_role=joined-node
  fi
}

# Deletes what `find_installation` found, asking before the site and the downloads. The site goes
# first, through dotc, because that also removes its containers and native workloads; the profile
# entry, which holds dotc, goes last.
remove_installation() {
  if [ -d "$site_dir" ]; then
    if ! ask_yes_no "Delete your site? It holds the site's settings, keys and app data." no; then
      warn "Kept $site_dir. Its containers and native workloads stay too."
    elif [ -z "$dotc_command" ]; then
      fail "Can't delete the site: dotc isn't installed. Install Dotcore again, then uninstall it."
    else
      delete_site
    fi
  fi

  if [ -d "$cache_dir" ]; then
    if ! ask_yes_no "Delete your downloads ($(folder_size "$cache_dir"))? Model weights take long to download again." no; then
      info "Kept $cache_dir."
    else
      delete_cache
    fi
  fi

  if [ -n "$uninstall_entry" ]; then
    nix profile remove "$uninstall_entry" || fail "Removing '$uninstall_entry' from your Nix profile failed. See the Nix output above."
    success "Removed Dotcore from your Nix profile."
  fi
}

# Deletes the site through dotc by role: a manager deletes its site, a joined node leaves it. Both
# list the runtime resources and confirm on their own; a decline stops the uninstall here, so the
# profile entry and dotc stay for another try. Then removes the Docker images the site used.
delete_site() {
  if [ "$site_role" = joined-node ]; then
    "$dotc_command" node leave --site-dir "$site_dir" </dev/tty || fail "The node didn't leave its site. See the output above."
  else
    "$dotc_command" site delete --site-dir "$site_dir" </dev/tty || fail "The site wasn't deleted. See the output above."
  fi
  success "Deleted the site and its runtime resources."

  # The site's Nix roots went with its folder, so its images are now unused; images another site on
  # this machine still uses stay. gc lists the images and confirms on its own, and reads the
  # downloads folder, so it runs before that folder can be deleted.
  if "$dotc_command" gc --cache-dir "$cache_dir" </dev/tty; then
    success "Removed the Docker images Dotcore no longer uses."
  else
    warn "Docker images stay. Remove them later with: docker image ls 'dotcore-nix/*'"
  fi
}

delete_cache() {
  # Guard against a wrong path before deleting a whole folder.
  case "$cache_dir" in
    */dotcore) ;;
    *) fail "Won't delete $cache_dir: it isn't a dotcore folder. Delete it yourself if it's right." ;;
  esac
  rm -rf "$cache_dir"
  success "Deleted $cache_dir."
}

# Prints what the uninstall leaves behind and how to remove it. Docker images are counted, since
# gc may already have removed them all; they remain when the site was kept, gc was declined, or
# another site on this machine uses them.
print_leftovers() {
  info "These stay. Remove them yourself if you don't need them:"
  images=$(DOCKER_HOST=$(docker_endpoint) docker image ls --quiet --filter 'reference=dotcore-nix/*' 2>/dev/null | wc -l | tr -d ' ') || images=0
  if [ "${images:-0}" -gt 0 ]; then
    info "  $images Docker images Dotcore loaded: docker image ls 'dotcore-nix/*'"
  fi
  info "  Docker build cache, if Docker built images here: docker builder prune"
  info "  Nix store space Dotcore used: nix store gc"
  # Only the Determinate installer leaves a receipt; on NixOS, Nix is part of the system.
  if [ -f /nix/receipt.json ]; then
    info "  Nix itself, installed with the Determinate installer: /nix/nix-installer uninstall"
  elif [ ! -e /etc/NIXOS ]; then
    info "  Nix itself: remove it the way you installed it. Nix's own installer: $NIX_UNINSTALL_DOCS_URL"
  fi
}

# Prints the Docker daemon endpoint Dotcore uses: DOCKER_HOST when it is a Unix socket, else the
# system socket, never a Docker context.
docker_endpoint() {
  case "${DOCKER_HOST:-}" in
    unix://*) printf '%s\n' "$DOCKER_HOST" ;;
    *) printf '%s\n' "$DEFAULT_DOCKER_ENDPOINT" ;;
  esac
}

# Prints the Unix socket Dotcore uses, resolving DOCKER_HOST when it is one, else the system socket.
docker_socket_path() {
  case "${DOCKER_HOST:-}" in
    unix://*) printf '%s\n' "${DOCKER_HOST#unix://}" ;;
    *) printf '%s\n' "$DEFAULT_DOCKER_SOCKET" ;;
  esac
}

# Probes the socket with a bounded read-only request. It bypasses proxies and the user's curl
# config file (`-q` must come first) so a local check can't be redirected or made to fail
# elsewhere.
docker_socket_reachable() {
  socket="$1"
  command -v curl >/dev/null 2>&1 || return 1
  curl -q --noproxy '*' --max-time 5 --connect-timeout 3 --unix-socket "$socket" \
    -fsS http://localhost/_ping >/dev/null 2>&1
}

# Prints the site folder dotc uses when nothing else names one.
default_site_dir() {
  printf '%s\n' "${DOTCORE_SITE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/dotcore/site}"
}

# Succeeds when any Dotcore of this user runs, whatever its site.
dotcore_running() {
  pgrep -u "$(id -u)" -f '/bin/dotcore( |$)' >/dev/null 2>&1
}

# Sets `management_address` to the address dotc reaches the site's manager at: the management
# variable, else Dotcore's default. Sites don't record it, so this matches the `dotcore` started in
# the same environment. A wildcard listener is dialed on loopback, as the launcher does.
locate_management_address() {
  management_address="${DOTCORE_MANAGEMENT_ADDR:-$DEFAULT_MANAGEMENT_ADDR}"
  management_address="${management_address#http://}"
  case "$management_address" in
    0.0.0.0:*) management_address="127.0.0.1:${management_address#0.0.0.0:}" ;;
  esac
}

# Succeeds when something answers HTTP at `management_address`: the running site's manager. It
# bypasses proxies and the user's curl config file (`-q` must come first); without curl, nothing
# counts as answering.
management_address_answers() {
  command -v curl >/dev/null 2>&1 || return 1
  curl -q --noproxy '*' --max-time 5 --connect-timeout 3 -s -o /dev/null \
    "http://$management_address/" >/dev/null 2>&1
}

# Prints a top-level string field of a flat YAML document, without its quotes; enough for dotc's
# own output, whose paths hold no quote characters.
yaml_field() {
  printf '%s\n' "$1" | sed -n "s/^$2: *//p" | sed -e "s/^'\(.*\)'\$/\1/" -e 's/^"\(.*\)"$/\1/'
}

folder_size() {
  du -sh "$1" 2>/dev/null | cut -f1
}

# Prints the Dotcore profile entry as `name<TAB>original URL<TAB>store path`, or nothing. Entries
# are named after their flake URL (a checkout's folder name), so Dotcore is found by its bundle
# store path instead. Nix parses the profile's JSON because the host may have no jq.
find_profile_entry() {
  profile_json=$(nix profile list --json 2>/dev/null) || return 0
  # The single-quoted text is a Nix expression, not shell.
  # shellcheck disable=SC2016
  installer_profile_json="$profile_json" nix eval --raw --impure --expr '
    let
      elements = (builtins.fromJSON (builtins.getEnv "installer_profile_json")).elements;
      bundle = name: builtins.filter (path: builtins.match ".*-dotcore-bundle" path != null)
        (elements.${name}.storePaths or [ ]);
      names = builtins.filter (name: bundle name != [ ]) (builtins.attrNames elements);
      line = name: "${name}\t${elements.${name}.originalUrl or ""}\t${builtins.head (bundle name)}\n";
    in
    builtins.concatStringsSep "" (map line names)
  ' 2>/dev/null | head -n 1
}

# Prints the root of the Dotcore checkout holding this script, or fails when the script doesn't
# run from a checkout (piped from curl, `$0` names the shell, not a file).
find_checkout_root() {
  [ -f "$0" ] || return 1
  script_dir=$(cd -P "$(dirname "$0")" 2>/dev/null && pwd -P) || return 1
  [ "$(basename "$script_dir")" = installer ] || return 1
  root=$(dirname "$script_dir")
  [ -f "$root/flake.nix" ] && [ -e "$root/.git" ] || return 1
  printf '%s\n' "$root"
}

load_nix_profile() {
  # The Nix profile script reads variables that may be unset.
  set +u
  # shellcheck source=/dev/null
  . "$NIX_DAEMON_PROFILE"
  set -u
}

docker_install_remedy() {
  if [ "$(uname -s)" = Darwin ]; then
    hint "Install Docker Desktop: $DOCKER_DESKTOP_URL"
  else
    hint "Install Docker Engine: https://docs.docker.com/engine/install/"
  fi
  hint "Then run the installer again."
}

docker_permission_remedy() {
  hint "Add yourself to the docker group:"
  hint "  sudo usermod -aG docker $(id -un)"
  hint "Then log out fully, or reboot, and run the installer again. Open sessions keep their old groups."
}

docker_daemon_remedy() {
  if [ "$(uname -s)" = Darwin ]; then
    hint "Start Docker Desktop. In its Settings > Advanced, allow the default Docker socket:"
    hint "Dotcore uses /var/run/docker.sock."
  else
    hint "Start the Docker daemon, for example: sudo systemctl start docker"
  fi
  hint "Then run the installer again."
}

# Asks a yes or no question on the terminal and succeeds on yes. An empty answer picks the default,
# `yes` or `no`.
ask_yes_no() {
  question="$1"
  default="$2"
  if [ "$default" = yes ]; then
    keys="Y/n"
  else
    keys="y/N"
  fi

  while true; do
    printf '\n%s %s ' "$(style tty 1 "$question")" "$(style tty 36 "[$keys]")" >/dev/tty
    IFS= read -r answer </dev/tty || fail "No answer: the terminal closed."

    case "${answer:-$default}" in
      [Yy] | [Yy][Ee][Ss]) return 0 ;;
      [Nn] | [Nn][Oo]) return 1 ;;
    esac
    printf '%s\n' "$(style tty 33 "Answer y or n.")" >/dev/tty
  done
}

# Asks a question on the terminal and prints the chosen key. Each option is `key:description`; an
# empty answer picks the default key.
ask_choice() {
  question="$1"
  default="$2"
  shift 2

  while true; do
    {
      printf '\n%s\n' "$(style tty 1 "$question")"
      index=1
      for option in "$@"; do
        marker=""
        [ "${option%%:*}" = "$default" ] && marker=" $(style tty 2 "(default)")"
        printf '  %s %s%s\n' "$(style tty 36 "$index)")" "${option#*:}" "$marker"
        index=$((index + 1))
      done
      printf '%s ' "$(style tty 1 "Choice [1-$#]:")"
    } >/dev/tty

    IFS= read -r answer </dev/tty || fail "No answer: the terminal closed."

    if [ -z "$answer" ]; then
      printf '%s\n' "$default"
      return 0
    fi
    index=1
    for option in "$@"; do
      if [ "$answer" = "$index" ]; then
        printf '%s\n' "${option%%:*}"
        return 0
      fi
      index=$((index + 1))
    done
    printf '%s\n' "$(style tty 33 "Pick a number from 1 to $#.")" >/dev/tty
  done
}

step() {
  printf '\n%s %s\n' "$(style 1 '1;34' '==>')" "$(style 1 1 "$1")"
}

info() {
  printf '    %s\n' "$1"
}

command_line() {
  printf '\n        %s\n\n' "$(style 1 '1;36' "$1")"
}

success() {
  printf '    %s\n' "$(style 1 32 "$1")"
}

warn() {
  printf '    %s\n' "$(style 1 33 "$1")"
}

hint() {
  printf '    %s\n' "$1" >&2
}

error() {
  printf '\n%s %s\n' "$(style 2 '1;31' 'Error:')" "$(style 2 1 "$1")" >&2
}

fail() {
  error "$1"
  exit 1
}

# Decides once which outputs show colors: inside a command substitution, stdout is a pipe even when
# the text ends up on the terminal. NO_COLOR and a dumb terminal turn colors off.
detect_colors() {
  color_stdout=false
  color_stderr=false
  color_tty=false
  if [ -z "${NO_COLOR:-}" ] && [ "${TERM:-dumb}" != dumb ]; then
    color_tty=true
    [ -t 1 ] && color_stdout=true
    [ -t 2 ] && color_stderr=true
  fi
  return 0
}

# Prints text with ANSI SGR codes (such as `1;34`) when its target shows colors: 1 for stdout, 2
# for stderr, `tty` for prompts.
style() {
  case "$1" in
    1) enabled="$color_stdout" ;;
    2) enabled="$color_stderr" ;;
    *) enabled="$color_tty" ;;
  esac

  if "$enabled"; then
    printf '\033[%sm%s\033[0m' "$2" "$3"
  else
    printf '%s' "$3"
  fi
}

main "$@"
