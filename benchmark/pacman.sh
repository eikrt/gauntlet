# Checks a Pac-Man built for /benchmark pacman. Runs with bash in the project
# directory, in the agent's sandbox; logs go to $OUT. Prints @key=value lines;
# pacman.lua says what each key is worth.
export CARGO_TERM_COLOR=never
SHELL=$(command -v bash)
export SHELL
say() { echo "@$1=$2"; }

if [ -d src ]; then say lines "$(find src tests -name '*.rs' -exec cat {} + 2>/dev/null | wc -l)"; fi
[ -f Cargo.toml ] || { echo "no Cargo.toml"; exit 0; }

timeout 400 cargo build --release >"$OUT/build.txt" 2>&1 || { tail -n 20 "$OUT/build.txt"; exit 0; }
say build 1
grep -q '^warning' "$OUT/build.txt" || say clean 1

if timeout 200 cargo test >"$OUT/test.txt" 2>&1; then
    passed=$(grep -oE '[0-9]+ passed' "$OUT/test.txt" | awk '{ n += $1 } END { print n + 0 }')
    say tests_passed "$passed"
    [ "$passed" -ge 3 ] && say tests 1
fi

# Play it in a terminal of the promised size (no tmux status line).
printf 'set -g status off\nset -g default-terminal tmux-256color\n' >"$OUT/tmux.conf"
printf 'cargo run --release -q\necho "EXIT=$?"\nsleep 60\n' >"$OUT/play.sh"
t() { tmux -f "$OUT/tmux.conf" -L gbench "$@"; }
cap() { t capture-pane -p 2>/dev/null; }
score() { cap | grep -oiE 'score[^0-9]{0,5}[0-9]+' | head -n 1 | grep -oE '[0-9]+$' | sed 's/^0*\(.\)/\1/'; }
trap 't kill-server 2>/dev/null' EXIT
t new-session -d -x 100 -y 45 "bash '$OUT/play.sh'" || exit 0

sleep 2.5
cap >"$OUT/screen.txt"
first=$(score)
ink=$(tr -d '[:space:]' <"$OUT/screen.txt" | wc -m)
if [ "$ink" -ge 100 ] && ! grep -q 'EXIT=' "$OUT/screen.txt"; then
    say starts 1
else
    head -n 20 "$OUT/screen.txt"
    exit 0
fi
grep -qE 'Score: *[0-9]+' "$OUT/screen.txt" && grep -qE 'Lives: *[0-9]+' "$OUT/screen.txt" && say status 1
pellets=$(grep -o '·' "$OUT/screen.txt" | wc -l)
say pellets "$pellets"
[ "$pellets" -ge 30 ] && [ "$ink" -ge 200 ] && say maze 1

# Ghosts move with no key pressed. Digits don't count, they could be a clock.
cap | tr -d '0-9' >"$OUT/a.txt"
for _ in 1 2 3; do
    sleep 0.7
    cap | tr -d '0-9' >"$OUT/b.txt"
    cmp -s "$OUT/a.txt" "$OUT/b.txt" || { say moves 1; break; }
done

# Steer around and watch the score.
best=${first:-0}
for key in Left Up Right Down Left Down Right Up Left Up Right Down Left Down Right Up; do
    t send-keys "$key"
    sleep 0.4
    now=$(score)
    [ "${now:-0}" -gt "$best" ] && best=$now
done
cap >"$OUT/screen-after.txt"
say score "$best"
[ "$best" -gt "${first:-0}" ] && say scores 1

t send-keys q
for _ in 1 2 3 4 5 6; do
    sleep 0.5
    cap | grep -q 'EXIT=0' && { say quits 1; break; }
done
cap >"$OUT/screen-quit.txt"
exit 0
