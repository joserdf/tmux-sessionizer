#!/usr/bin/env bash
# alert_status.sh — fixed-width alert indicator + carcara-fallback model for the tmux status bar.
# Used via #() in a status-right/left format string.
#
# Part 1: reads $CACHE_DIR/status.cache (a single integer written by the
# showrunner Rust daemon) and prints a fixed-width alert counter.
# Part 2: finds the carcara-fallback pane (opencode, window name contains
# "fallback") and prints its current model and paused state, so the status
# bar always shows which model is really being used when chatgpt/Claude hit
# quota and the fallback pauses.

set -u

CACHE_DIR="${SESSIONIZER_CACHE_DIR:-$HOME/.cache/tmux-sessionizer}"
status_file="$CACHE_DIR/status.cache"

# ---- Part 1: alert counter -------------------------------------------------
n=0
if [ -f "$status_file" ]; then
    n=$(cat "$status_file" 2>/dev/null || echo 0)
    case "$n" in
        *[!0-9]*) n=0 ;;
    esac
fi

# ---- Part 2: carcara-fallback model ----------------------------------------
fallback_info=""
# Find a pane whose window name contains "fallback" and whose command is opencode.
pane_id=$(tmux list-panes -a -F "#{window_name} #{pane_id} #{pane_current_command}" 2>/dev/null \
    | awk 'tolower($1) ~ /fallback/ && $3 == "opencode" { print $2; exit }')

if [ -n "$pane_id" ]; then
    # Capture the last 30 lines of the fallback pane and look for the routing line.
    line=$(tmux capture-pane -pt "$pane_id" -S -30 2>/dev/null \
        | grep '● carcara-fallback: Model routing:' | tail -n 1)

    if [ -n "$line" ]; then
        # Extract the model after " · fallback " and before the next " · "
        model=$(printf '%s' "$line" | sed 's/.* · fallback //' | sed 's/ · .*//')
        # Extract the primary model after "Model routing: " and before " · "
        primary=$(printf '%s' "$line" | sed 's/.*Model routing: //' | sed 's/ · .*//')

        paused=0
        if printf '%s' "$line" | grep -q 'paused'; then
            paused=1
        fi

        if [ "$paused" -eq 1 ]; then
            fg="red"
            mark="⏸"
        else
            fg="green"
            mark="▶"
        fi

        if [ -n "$model" ]; then
            fallback_info=" #[fg=$fg]$mark $model#[default]"
            if [ -n "$primary" ]; then
                fallback_info=" #[fg=$fg]$mark $model #[fg=brightblack](primary $primary)#[default]"
            fi
        fi
    fi
fi

# Print fixed-width: alert counter + fallback model (empty when none found).
printf '#[fg=red]⚠ %-3s#[default]%s' "$n" "$fallback_info"
