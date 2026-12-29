#!/usr/bin/env bash
# The push tier of a pushed commit, the quick check, the merge check's Windows part, or the nightly
# run, as a fleet job (scripts/check.sh push, quick, windows, nightly).
#
#   scripts/lib/fleet-gate.sh MODE LIST TREE LIST_HASH IDENTITY WHERE COMMIT [BASE]
#
# MODE push: submits a job of kind owlrs.gate that runs the commit's own scripts/lib/gate-job.sh on
# COMMIT (its tree TREE) with the changed files of LIST. The job yields to timed work: never
# started beside it, stopped when a timed job of higher priority wants its host. It runs on a
# Linux host with the test role.
# MODE quick: the same, for scripts/check.sh quick: gate-job.sh mode quick, which keeps a worktree,
# target and lock of its own on the host, so it never waits behind a push gate. Sized for clippy over the
# workspace and all tests of the changed crates (at 4 cores 6 to 35 minutes, every crate's 48 to
# 57): est_min 25, and no
# step deadline, as push has none: the wait for its lane's lock would count. Never a merge gate: it lands
# nothing.
# MODE nightly (LIST empty): first a job of its own for the outside check (below), then the same, for
# scripts/check.sh nightly: gate-job.sh mode nightly, every
# test in its full form, in push's worktree, target and lock on the host (one build for both; a push
# gate there waits for it), of push's fleet kind, placed by the fleet as push's is. Sized by measurement
# (below). Never a merge gate: it lands nothing.
# MODE windows (LIST: the suite contracts it runs, none listed for all): a job of kind owlrs.any on
# any Windows host with what the tier uses there (below, `has`, in the fleet config's names), which
# runs the commit's own scripts/lib/windows-job.ps1 and through it its scripts/check.sh windows.
# MODE stack (LIST empty): the same job on the same hosts, running scripts/check.sh stack (the stack
# guard in the release profile) in place of windows (windows-job.ps1's TIER argument). Never a merge gate.
# NRESE_GATE_BORROW: the gate may run in the host's other lane when its own is taken (gate-job.sh); a
# landing's or main's job isn't told (gate-key.sh may_borrow), so it waits for its own.
# NRESE_GATE_HOSTS: only these hosts. It follows the job and reads its result: valid only when it
# is for TREE, LIST_HASH, this tier and IDENTITY (the toolchain and the flags,
# scripts/lib/gate-key.sh) and left no tracked file changed; for windows also only when the suite
# ran with the Python runtime COMMIT declares (gate_runtime), as the record states it.
# Before it submits, it notes the job (gate-key.sh gate_note), and the next call for the same gate (the
# note's key) takes the newest noted job up in place of submitting one, if that waits, runs or ended with a
# result: a follower that was killed leaves its job to the next. A note whose job the fleet doesn't know or
# never started is passed over. A landing takes up a waiting or running job of its own class only (a
# package's can be stopped for timed work). A job taken up is judged as any, and never cancelled here; where
# its record is no verdict, this call submits its own. The newest job decides: if it failed, that is the
# verdict until NRESE_GATE_REPAIR, and no older job's pass is recorded over it. NRESE_GATE_RERUN: a new job
# in any case; so is a nightly run, whose pass is its day's. Whoever drops a commit cancels its job by hand
# (it says how).
# NRESE_GATE_REPAIR: what was repaired since this gate failed for a cause outside the tree, and the
# evidence. The fleet refuses a failed job's rerun without it, and escalates the same failure again.
#
# The merge check's jobs are the fleet's merge gates (`priority_class = "merge-gate"`, a class its
# config ranks): either tier's job when COMMIT lands, i.e. NRESE_PUSH_REF, the ref it goes to, is
# refs/heads/refactor/engine-v2 or a release branch, refs/heads/release/<name> (gate-key.sh
# landing_ref): the pre-push hook's, or by hand the caller's
# word (a merge check run before its push states it for both tiers). A package's push or Windows
# check isn't one, a merge among its commits or not (PR #69), nor a
# check by hand that names no ref.
#
# A failure on a host whose failures don't count alone (NRESE_GATE_UNCONFIRMED_HOSTS, default
# the private overlay's [fleet] gate_unconfirmed: the development machine and its WSL VM, its RAM
# never formally verified) is reported as unconfirmed and the gate runs again on another host
# (NRESE_GATE_CONFIRM_HOSTS, default its gate_confirm, for windows gate_confirm_windows;
# benches/suite/suitekit/hosts.py fleet). The tree fails only if that run fails too; if it
# passes, the pass counts and both jobs are named as a possible fault of the first host.
# Without a configured unconfirmed-host list or an explicit override there is no verdict.
#
# Exit: 0 passed (WHERE then names the job, its host and the CPU, and in a second line the commit it ran
# on), 1 failed (its log is shown),
# 75 no verdict (a job lost with its host: WHERE says where the next call can run it): no FLEET_OWNER,
# the fleet refused or didn't answer, no host started it within
# NRESE_GATE_START_S (default 180 s; again after a host stopped it; longer while the fleet expects it
# to start in time for the tier's estimate to end within the limit), it ran past NRESE_GATE_MAX_S
# (default 10800 s), or its result is missing or for something else. For push and quick without a terminal
# the defaults are 86400 and 93600 s. The job is cancelled then (theirs is left on a silent fleet or an interrupt),
# and nothing runs here instead: no verdict, no push. For windows the start window is 1800 s.
set -u
mode=$1 list=$2 tree=$3 list_hash=$4 identity=$5 where=$6 commit=$7 base=${8:-}
cd "$(git rev-parse --show-toplevel)" || exit 75
export NRESE_FLEET_POLL_S=${NRESE_GATE_POLL_S:-10}
fleet_label="fleet gate"
# shellcheck source=fleet-job.sh
. scripts/lib/fleet-job.sh
start_s=${NRESE_GATE_START_S:-180}
max_s=${NRESE_GATE_MAX_S:-10800}
# fleet_hosts NAME: a configured [fleet] list, space-separated. An absent list fails.
fleet_hosts() { python -I benches/suite/suitekit/hosts.py fleet "$1"; }
no_verdict() {
  fleet_say "$*: no verdict, so no pass"
  fleet_cancel
  exit 75
}

unconfirmed=${NRESE_GATE_UNCONFIRMED_HOSTS:-$(fleet_hosts gate_unconfirmed)} || no_verdict "can't read unconfirmed hosts"
unconfirmed=" $unconfirmed "
fleet_ready || no_verdict "no fleet to ask"
[ "$(git rev-parse "$commit^{tree}" 2> /dev/null)" = "$tree" ] || no_verdict "commit $commit isn't tree $tree"
# shellcheck source=gate-key.sh
. scripts/lib/gate-key.sh
runtime=""
if [ "$mode" = windows ] || [ "$mode" = stack ]; then
  runtime=$(gate_runtime "$commit") || no_verdict "commit $commit declares no Python runtime for the suite"
fi

# What a tier asks for (cores also bound its compilers; the step's slice caps its memory on
# Linux, scripts/cargo-guarded.sh's job object on Windows).
os=linux kind=owlrs.gate confirm_list=gate_confirm
reason="the $mode gate of a pushed commit (scripts/check.sh); no push without it"
deadline=""
case $mode in
  push)
    cores=${NRESE_GATE_CORES:-8} ram=${NRESE_GATE_RAM_GB:-12} est=${NRESE_GATE_EST_MIN:-40}
    # A gate withdrawn from the fleet's queue loses its place there: a day for its start and two hours more in
    # all (four hours were too few on 24 Dec 2026). A follower that ends sooner leaves the job, and the next call
    # takes it up. At a terminal someone waits: the limits above.
    [ -t 2 ] || { start_s=${NRESE_GATE_START_S:-86400} max_s=${NRESE_GATE_MAX_S:-93600} fleet_leave=1; } ;;
  quick)
    # One ask for every package, set here alone, as the fleet's queue goes by what jobs ask. Measured (24 Dec 2026,
    # 28 runs, one of every crate's tests): at most 6.1 GB resident, 0.7 to 5.4 cores on average.
    cores=4 ram=8 est=${NRESE_GATE_EST_MIN:-25}
    [ -z "${NRESE_GATE_CORES:-}${NRESE_GATE_RAM_GB:-}" ] \
      || fleet_say "quick asks $cores cores and $ram GB, as measured: NRESE_GATE_CORES and NRESE_GATE_RAM_GB don't change it"
    [ -t 2 ] || { start_s=${NRESE_GATE_START_S:-86400} max_s=${NRESE_GATE_MAX_S:-93600} fleet_leave=1; }  # as push's
    reason="the quick check of a package before it is filed (scripts/check.sh quick); it lands nothing" ;;
  nightly)
    # Measured (24 Dec 2026, 8 cores, a warm target): 2,979 s whole, the tests 752 s, the seeds steps 960 s, the
    # contracts 592 s. Its memory over 14 runs of 21 to 26 Dec 2026: at most 6.6 GB resident; up to 17.6 GB
    # with the file cache, which a smaller ask gives back. est half as much again for a cold build. The step deadline
    # leaves room for the wait behind a push gate, whose lock it takes. The start window four hours: an 8-core
    # ask once waited past one. The whole wait a start window and a step deadline.
    cores=${NRESE_GATE_CORES:-8} ram=${NRESE_GATE_RAM_GB:-8} est=${NRESE_GATE_EST_MIN:-75} deadline=180
    start_s=${NRESE_GATE_START_S:-14400} max_s=${NRESE_GATE_MAX_S:-$((start_s + deadline * 60))}
    reason="the nightly run: every test in its full form (scripts/check.sh nightly); it lands nothing" ;;
  windows | stack)
    # 9 GB: the suite's measured peak is 7.5 GB (five runs on the Windows host). The fleet admits a job
    # there only with 16 GB available and its ask within available less the 6.3 GB headroom, so a
    # 9 GB job admitted at 16 GB that peaks at 7.5 GB still leaves 8.5 GB, clear of the 4 GB
    # eviction floor. 16 GB kept checks waiting while 11-15 GB
    # was free.
    # 6 cores: the Rust tests took 1,213 s six at a time, 1,632 s four at a time (29 Dec 2026). That job used 3.9
    # cores on average, 5.7 in its busiest five minutes. est: an estimate from it.
    cores=${NRESE_GATE_CORES:-6} ram=${NRESE_GATE_RAM_GB:-9} est=${NRESE_GATE_EST_MIN:-45}
    os=windows kind=owlrs.any confirm_list=gate_confirm_windows start_s=${NRESE_GATE_START_S:-1800}
    # What the tier uses there, in the fleet config's names: `rust`, rustup with its MSVC toolchain
    # and linker (scripts/lib/windows-job.sh installs the tree's pinned release). The rest comes with
    # every Windows host of the fleet, unnamed: Git Bash, a stdlib `python` on PATH (the cache's
    # lock), long paths, PowerShell 5.1 with Add-Type, outbound HTTPS.
    # The suite's Python and packages the job brings itself (scripts/lib/suite-python.sh).
    has='["rust"]'
    reason="the merge check's Windows part (scripts/check.sh windows); no merge without it"
    # The stack guard on Windows (scripts/check.sh stack), through the same job: its release build and
    # four tests estimated at 16 min, x 1.5. 9 GB: the same release build of nrese-server and its `it`
    # tests at 4 build jobs, with these tests run, is expected at 6.3 GB on the Windows host (the
    # fleet's record of five runs). Its tier is a step argument (windows-job.ps1), so the fleet
    # measures it apart from the Windows part's test-profile build.
    [ "$mode" = windows ] || { cores=${NRESE_GATE_CORES:-4} est=${NRESE_GATE_EST_MIN:-24}; reason="the stack guard on Windows (scripts/check.sh stack)"; } ;;
  *) cores=${NRESE_GATE_CORES:-2} ram=${NRESE_GATE_RAM_GB:-4} est=${NRESE_GATE_EST_MIN:-10} ;;
esac
# Its compilers: at most four for the Windows part. Six ran out of its 9 GB in five checks of five, four in 2 of 30
# (scripts/check.sh windows_compile then goes on with half of them).
compilers=$cores
[ "$mode" != windows ] || [ "$cores" -le 4 ] || compilers=4
priority=${NRESE_GATE_PRIORITY:-600}
# The merge check's jobs (above): either tier's, for a commit that lands (gate-key.sh landing_ref:
# engine-v2 or a release branch).
class=""
if { [ "$mode" = push ] || [ "$mode" = windows ]; } && landing_ref "${NRESE_PUSH_REF:-}"; then
  class=merge-gate
fi
own_lane=""
may_borrow "${NRESE_PUSH_REF:-}" || own_lane=1
# A list longer than a step carries well within the fleet's 64 KB request is made on the host from
# BASE..COMMIT, under git's defaults whatever the host's configuration (renames, their limit,
# quoting, order); gate-job.sh checks it against LIST_HASH as it checks a list sent whole.
long=""
if [ "$mode" != windows ] && [ "$(wc -c < "$list")" -gt 16384 ]; then
  long=1
  [ -n "$base" ] && base=$(git rev-parse -q --verify "$base^{commit}") || no_verdict "a list this long needs its base"
fi
from_git='l=$(git -c core.quotePath=false diff --no-renames -O/dev/null --name-only "$4" "$5") || exit 3
IFS="
"; set -f; set -- "$1" "$2" "$3" -- $l; exec bash scripts/lib/gate-job.sh "$@"'
job=$(mktemp)
trap 'rm -f "$job"' EXIT
key=$(gate_key "$mode" "$tree" "$list_hash" "$identity")
fresh=${NRESE_GATE_RERUN:-} rechecks=""
mine=""  # the jobs this call had, taken up or submitted, the first one first
# In an id after its second: two calls in one second have two jobs. Six digits, which the fleet leaves out of
# the name it keeps a job's history by.
own=$(printf -- '-%06d' $$)
# The latest start a follower waits for, in minutes: its window's end or, where the fleet expects a start in
# time, the limit less the estimate. A job left behind that hasn't started by then the fleet ends.
start_deadline=$(awk -v s="$start_s" -v m="$max_s" -v e="$est" \
  'BEGIN { l = m - e * 60; if (l < s) l = s; l /= 60; if (l < 1) l = 1; print int(l) + (l > int(l)) }')
[ "$mode" != nightly ] || fresh=1
[ -z "$fresh" ] || fleet_leave=""  # the next forced call takes no job up: an ended follower's goes with it

# take_up: the newest job noted for this gate as this call's (sets fleet_id, mine, ran_on, rechecks), if
# it is one to follow (above).
take_up() {
  local id on its_class first state
  while [ -z "$fresh" ] && read -r id on its_class first; do
    state=$(fleet_job_now "$id") || no_verdict "the fleet doesn't say how $id stands, submitted before for this gate"
    case $state in
      unknown | never) continue ;;
      pending | staging | running) [ -z "$class" ] || [ "$its_class" = "$class" ] || return 1 ;;
      failed) [ -z "${NRESE_GATE_REPAIR:-}" ] || return 1 ;;
      done) ;;
      *) return 1 ;;
    esac
    fleet_id=$id fleet_taken=1 mine=$id ran_on=$on rechecks=$first
    fleet_say "taken up ($state; submitted before for $on): nothing new is submitted"
    return 0
  done < <(gate_noted "$key")
  return 1
}

# elsewhere: where this call's Windows job was lost with its host, WHERE says which others the fleet would run it on (its
# check of the same job, under another id and held to no host), each that can't take it now with the fleet's reason. Not for
# a Linux job: on a landing push the variable would bind the Windows part too. Nor for a confirming run (rechecks), whose
# pass on a first call would hide the failure.
elsewhere() {
  [ "$os" = windows ] && [ -z "$rechecks" ] || return 0
  [ "$(timeout --kill-after=10 60 "$fleet_bin" results "$fleet_id" --json 2> /dev/null | fleet_field result.cause)" = host-lost ] || return 0
  # One taken up from an earlier call: this one has no job file of its own to ask with.
  [ -s "$job" ] || { echo "$fleet_host was lost while it ran: the next call submits it again" > "$where"; return; }
  sed -i 's/^id = "\(.*\)"$/id = "\1-again"/; /^hosts = /d' "$job"
  timeout --kill-after=10 60 "$fleet_bin" check "$job" --json 2> /dev/null | python -c '
import json, sys
lost, said = sys.argv[1], sys.argv[1] + " was lost while it ran"
try:
    hosts = [h for h in json.load(sys.stdin)["jobs"][0]["hosts"] if h["verdict"] != "never" and h["host"] != lost]
except (ValueError, LookupError, TypeError):
    sys.exit(print(said + "; the fleet didn\x27t say where else it can run"))
why = lambda h: h.get("reason_typed") or {}
closed = [h["host"] for h in hosts if why(h).get("rule") or why(h).get("code") == "unreachable"]
free = [h for h in hosts if h["host"] not in closed]
held = "closed now: " + " ".join(closed)
if free:
    notes = [h["host"] + " not yet: " + " ".join(str(h.get("reason")).split())[:90] for h in free if h["verdict"] == "later"]
    notes += [held] * bool(closed)
    print(said + ": call again with NRESE_GATE_HOSTS=\x27" + " ".join(h["host"] for h in free) + "\x27"
          + (" (" + "; ".join(notes) + ")" if notes else ""))
else:
    print(said + ("; " + held + ", and no other can run it" if closed else ", and no other host of the fleet can run it"))' \
    "$fleet_host" 2> /dev/null | tr -d '\r' > "$where"
}

# gate HOSTS: one gate job (on one of HOSTS, if any), followed to its end; sets verdict, log, host.
gate() {
  take_up || submit "$1"
  # The tier's estimate in seconds: a start the fleet expects holds the window open only if a run
  # that long still ends within the limit (fleet-job.sh).
  fleet_follow "$start_s" "$max_s" "$(awk -v m="$est" 'BEGIN { printf "%d", m * 60 }')" || no_verdict "no result"
  judge
  case $verdict in
    passed* | failed*) ;;
    *) [ -n "$fleet_taken" ] || { elsewhere; no_verdict "its result doesn't count: ${verdict#invalid }"; }
       fleet_say "its result doesn't count: ${verdict#invalid }; a new job runs"
       fresh=1 rechecks=""
       gate "$1" ;;
  esac
}

# submit HOSTS: a new job, noted before it exists.
submit() {
  # The first job's id at the outside check's second (below); a re-check's at its own.
  local noted="gate-$mode-${tree:0:10}-${stamp:-$(date +%s)$own}"
  mine="${mine:+$mine }$noted" ran_on=$commit stamp="" fleet_id="" fleet_taken=""
  {
    echo "id = $(q "$noted")"
    echo 'group = "gate"'
    # The fleet refuses the same job again after a failure it diagnosed as the job's own. A rerun
    # for a cause outside the tree says what was repaired, with its evidence (NRESE_GATE_REPAIR).
    if [ -n "${NRESE_GATE_REPAIR:-}" ]; then
      echo 'spec = 12'
      echo "repair = $(q "$NRESE_GATE_REPAIR")"
    fi
    echo "kind = $(q "$kind")"
    # 600 by default; a gate someone waits for may say so (NRESE_GATE_PRIORITY with its reason).
    echo "priority = $priority"
    echo "priority_reason = $(q "${NRESE_GATE_REASON:-$reason}")"
    [ -z "$class" ] || echo "priority_class = $(q "$class")"
    echo "est_min = $est"
    echo "start_deadline_min = $start_deadline"
    [ -z "$deadline" ] || echo "step_deadline_min = $deadline"
    if [ "$mode" = windows ]; then
      printf 'steps = [["powershell", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", %s, %s]]\n' \
        '"scripts/lib/windows-job.ps1"' "$(q "$tree")"
    elif [ "$mode" = stack ]; then
      printf 'steps = [["powershell", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", %s, %s, "stack"]]\n' \
        '"scripts/lib/windows-job.ps1"' "$(q "$tree")"
    elif [ -n "$long" ]; then
      printf 'steps = [["bash", "-c", %s, "gate-list", %s, %s, %s, %s, %s]]\n' "$(q "$from_git")" \
        "$(q "$mode")" "$(q "$tree")" "$(q "$list_hash")" "$(q "$base")" "$(q "$commit")"
    else
      printf 'steps = [["bash", "scripts/lib/gate-job.sh", %s, %s, %s, "--"' "$(q "$mode")" "$(q "$tree")" "$(q "$list_hash")"
      while IFS= read -r file; do printf ', %s' "$(q "$file")"; done < "$list"
      echo ']]'
    fi
    echo '[env]'
    # Its tests too: the fleet caps a slice's memory, not its CPUs, and a host shared with its
    # people (a presence cap) gets no more than the ask.
    echo "CARGO_BUILD_JOBS = $(q "$compilers")"
    echo "NEXTEST_TEST_THREADS = $(q "${NEXTEST_TEST_THREADS:-$cores}")"
    echo "RUST_TEST_THREADS = $(q "$cores")"
    # Windows has no slice: the build's own job object holds it to the ask.
    [ "$mode" != windows ] && [ "$mode" != stack ] || echo "NRESE_MEMORY_CAP_GB = $(q "$ram")"
    # The suite contracts the Windows part runs: LIST's (scripts/check.sh windows_contracts); none, all.
    [ "$mode" != windows ] || [ ! -s "$list" ] || echo "NRESE_CONTRACTS = $(q "$(paste -sd ' ' "$list")")"
    for var in NRESE_TARGET_CPU RUSTFLAGS NRESE_W3C_OPTIONAL NRESE_GATE_BUDGET_GB NRESE_GATE_DAY; do
      [ -z "${!var:-}" ] || echo "$var = $(q "${!var}")"
    done
    [ -z "${NRESE_GATE_BORROW:-}" ] || [ -n "$own_lane" ] || echo "NRESE_GATE_BORROW = $(q "$NRESE_GATE_BORROW")"
    echo '[requires]'
    echo "os = $(q "$os")"
    echo "cores = $cores"
    echo "ram_gb = $ram"
    [ "$mode" != windows ] && [ "$mode" != stack ] || echo "has = $has"
    if [ -n "$1" ]; then
      printf 'hosts = ['
      local h sep=""
      for h in $1; do printf '%s%s' "$sep" "$(q "$h")"; sep=", "; done
      echo ']'
    fi
    echo '[[inputs]]'
    echo 'name = "checkout"'
    echo "source = { git = $(q "$(fleet_repo)"), rev = $(q "$commit") }"
  } > "$job"
  gate_note "$key" "$noted $commit ${class:--}${rechecks:+ $rechecks}" || no_verdict "the job can't be noted"
  fleet_submit "$job" || no_verdict "the fleet refused the job"
  fleet_say "submitted (priority $priority, asks $cores cores and $ram GB${1:+, on $1}; a start within $start_s s," \
    "a verdict within $max_s s, a start deadline of $start_deadline min${deadline:+, a step deadline of $deadline min});" \
    "if its commit is dropped: fleet cancel $fleet_id"
}

# judge: the ended job's result; sets verdict, log, host.
judge() {
  host=$fleet_host
  local results out
  results=$(fleet_results) || { elsewhere; no_verdict "no results came"; }
  out=$(find "$results" -name gate.json 2> /dev/null | head -1)
  [ -n "$out" ] || { verdict="invalid its result is missing (it ended $fleet_state)"; return; }
  log="$(dirname "$out")/gate.log"
  # A verdict only from a whole, consistent record of this job's last attempt where the fleet says
  # it ran: a pass needs the job done, check.sh's exit 0 and
  # its summary with every step at 0; a failure needs the job failed, exit 1 and a step that
  # failed. Anything else, or a record of another job, host or attempt, or (windows) of a run under
  # another Python runtime than the declared one, is no verdict.
  verdict=$(python - "$out" "$mode" "$tree" "$list_hash" "$identity" "${NRESE_W3C_OPTIONAL:+1}"       "$fleet_state" "$fleet_id" "$fleet_host" "$(dirname "$out")/attempt" "$runtime" "$own_lane" << 'EOF'
import json, sys
path, mode, tree, list_hash, identity, w3c, state, job, host, attempt_file, runtime, own_lane = sys.argv[1:13]
r = json.load(open(path, encoding="utf-8"))
try:
    attempt = open(attempt_file, encoding="utf-8").read().strip()
except OSError:
    attempt = None
want = {"tier": mode, "tree": tree, "list_hash": list_hash, "identity": identity,
        "w3c_optional": bool(w3c), "tracked_changes": "", "job": job, "fleet_host": host,
        "attempt": attempt, "summary": True, "runtime": runtime or None}
if own_lane and state == "done":  # never a borrowed lane's pass; a failure there is one
    want["lane"] = None
wrong = [f"{k} {r.get(k)!r}, not {v!r}" for k, v in want.items() if r.get(k) != v]
steps = r.get("steps") or []
failing = [s["name"] for s in steps if s.get("code") != 0]
if wrong:
    print("invalid " + "; ".join(wrong))
elif not steps:
    print("invalid no steps in its summary")
elif state == "done" and r.get("code") == 0 and not failing:
    print(f"passed {r['fleet_host']} cpu={r['cpu']}" + (" lane=borrowed" if r.get("lane") else ""))
elif state == "failed" and r.get("code") == 1 and failing:
    print(f"failed on {r['fleet_host']}: " + ", ".join(failing))
else:
    print(f"invalid the job {state}, check.sh's exit {r.get('code')!r}, failed steps {failing}: they disagree")
EOF
  )
}

# The nightly run's outside check (scripts/check.sh nightly-outside), a job of its own: it starts
# containers, which the gate's own job never may. Submitted before the nightly run, and never followed:
# its verdict and counts are its own results (gate.json, tier nightly-outside, as a gate job's; check.log;
# outside/outside.json), and the nightly run's doesn't wait for them. Its id is the nightly run's with
# -outside after the tier, at the same second. Its hosts: the private overlay's [fleet] gate_outside
# (benches/suite/suitekit/hosts.py fleet), or NRESE_GATE_OUTSIDE_HOSTS; with neither it isn't submitted,
# and the run says so. NRESE_GATE_NO_OUTSIDE: not submitted.
stamp=$(date +%s)$own
outside_hosts=""
if [ "$mode" = nightly ] && [ -z "${NRESE_GATE_NO_OUTSIDE:-}" ]; then
  outside_hosts=${NRESE_GATE_OUTSIDE_HOSTS:-$(fleet_hosts gate_outside 2> /dev/null)}
  for target in $outside_hosts; do
    [[ $target =~ ^[A-Za-z0-9_.-]+$ ]] || no_verdict "invalid outside check host"
  done
  [ -n "$outside_hosts" ] || fleet_say "the outside check wasn't submitted: no hosts for it (the private" \
    "overlay's [fleet] gate_outside, or NRESE_GATE_OUTSIDE_HOSTS); the nightly run goes on without it"
fi
if [ -n "$outside_hosts" ]; then
  {
    echo "id = $(q "gate-nightly-outside-${tree:0:10}-$stamp")"
    echo 'group = "gate"'
    echo 'kind = "owlrs.any"'
    echo "priority = $priority"
    echo 'priority_reason = "the nightly run'"'"'s outside check (scripts/check.sh nightly-outside); it lands nothing"'
    # Its own ends (scripts/check.sh): 30 minutes for the build, then 45 for both blocks; the deadline leaves 10 more.
    # Measured on 26 Dec 2026 on a full host: 36 minutes in all, the fixed block cut six seeds short.
    # Its asks hold the references: three workers with two each, up to six containers of at most 2 GB (outside.sh).
    # They run outside the job's own scope, so the fleet's record of what it used (3.1 GB) leaves them out.
    echo 'est_min = 35'
    echo 'step_deadline_min = 85'
    # Pinned, as the fleet allows nothing else: its containers start inside outside.sh, out of the
    # fleet's sight, which a host with a memory envelope never admits (a container there must show its
    # cap in the step itself). A host joins gate_outside once it has Docker, can build images and has no
    # envelope.
    echo 'pin_reason = "Docker containers the fleet cannot see: only hosts without a memory envelope admit them"'
    printf 'steps = [["bash", "scripts/lib/outside-job.sh", %s, %s, %s]]\n' \
      "$(q "$tree")" "$(q "$list_hash")" "$(q "$identity")"
    echo '[env]'
    echo 'NRESE_ON_BUILD_HOST = "1"'
    echo 'CARGO_BUILD_JOBS = "6"'
    echo '[requires]'
    echo 'os = "linux"'
    echo 'roles = ["test"]'
    echo 'has = ["docker", "docker-build"]'
    echo 'cores = 6'
    echo 'ram_gb = 12'
    printf 'hosts = [%s]\n' "$(for target in $outside_hosts; do printf '%s, ' "$(q "$target")"; done | sed 's/, $//')"
    echo '[[inputs]]'
    echo 'name = "checkout"'
    echo "source = { git = $(q "$(fleet_repo)"), rev = $(q "$commit") }"
  } > "$job"
  if fleet_submit "$job"; then
    fleet_say "submitted, the nightly run's outside check; its verdict is its own (fleet results $fleet_id)"
  else
    fleet_say "the outside check wasn't submitted: the nightly run goes on without it"
  fi
  fleet_id=""
fi

gate "${NRESE_GATE_HOSTS:-}"
first=$fleet_id first_host=$host
# A confirming run taken up, as one submitted below.
[[ $verdict != passed* || -z $rechecks || $unconfirmed != *" $host "* ]] \
  || no_verdict "a confirmation from $host, unconfirmed itself, doesn't count (NRESE_GATE_RERUN=1 starts anew)"
if [[ $verdict == failed* && $unconfirmed == *" $host "* ]]; then
  sed -n '/^=== summary/,$p' "$log"
  confirm=${NRESE_GATE_CONFIRM_HOSTS:-$(fleet_hosts "$confirm_list")} || no_verdict "can't read confirmation hosts"
  eligible=""
  for target in $confirm; do
    [[ $target =~ ^[A-Za-z0-9_.-]+$ ]] || no_verdict "invalid confirmation host"
    [[ $unconfirmed == *" $target "* ]] || eligible="${eligible:+$eligible }$target"
  done
  [ -n "$eligible" ] || no_verdict "no confirmation host for $host"
  fleet_say "failed on $host: unconfirmed ($host); running it again on another host (log: $log)"
  fresh=1 rechecks="$first@$first_host"
  gate "$eligible"
  [[ " $eligible " == *" $host "* ]] || no_verdict "confirmation ran on an ineligible host"
  case $verdict in
    passed*)
      fleet_say "passed here after failing on $first_host ($first): a possible fault of $first_host, not of the tree" ;;
    failed*) fleet_say "failed again on $host, so the failure is the tree's (first $first on $first_host)" ;;
  esac
fi
case $verdict in
  passed*)
    # Back to the first job this call had: neither a confirmation nor a replacement hides a failure since. A
    # newer job that still runs doesn't hold the pass.
    while read -r newer _ && [ "$newer" != "${mine%% *}" ]; do
      [[ " $mine " != *" $newer "* ]] || continue
      state=$(fleet_job_now "$newer") || no_verdict "it passed, but the fleet doesn't say how the newer $newer stands"
      case $state in failed | lost) no_verdict "it passed, but the newer $newer, which decides, didn't ($state)" ;; esac
    done < <(gate_noted "$key")
    sed -n '/^=== summary/,$p' "$log"
    fleet_say "passed on ${verdict#passed }; its log: $log"
    # Where it passed; after a re-check, also the run it re-checked (its job and host).
    printf '%s\n' "fleet:$fleet_id@${verdict#passed }${rechecks:+ re-checking fleet:$rechecks (failed there)}" "$ran_on" > "$where" \
      || no_verdict "where it ran, and in which lane, can't be written"
    exit 0
    ;;
  *)
    cat "$log"
    fleet_say "${verdict#failed }: the tree fails the gate (log: $log)."
    exit 1
    ;;
esac
