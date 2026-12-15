# Each poll captures child resources before the Schedule prunes its history.
# Keep the latest status for each injection, including the application time.
def injections:
  [.[] | select(.kind != "Pod")]
  | group_by(.uid)
  | map(last | . as $resource
        | .status.experiment.containerRecords[]?
        | select(.id | contains("firewood-workload-0"))
        | [.events[]? | select(.type == "Succeeded")] as $history
        | $history[] | select(.operation == "Apply")
        | (.timestamp | fromdateiso8601) as $start
        | {action: $resource.action, start: $start});

# A kill is instantaneous. The controller records success after the runtime
# stops the container, so allow a few seconds for the acknowledgement.
def killed($faults; $time):
  any($faults[]; .action == "container-kill" and ((.start - $time) | fabs) <= 5);

def landed($faults):
  (.startedAt | fromdateiso8601) as $start
  | (.finishedAt | fromdateiso8601) as $time
  | [$faults[] | select(.start >= $start)] as $current
  | if $scenario == "container-kill" then
      .exitCode == 137 and killed($current; $time)
    else false end;

injections as $faults
| ($events | split("\n") | map(split(" "))) as $lines
| ([$lines[] | select(.[1] == "START") | .[0] | fromdateiso8601] | max) as $lastStart
| [.[] | select(.kind == "Pod") | .status.containerStatuses[]?
   | select(.name == "workload") | .lastState.terminated // empty
   | select((.finishedAt | fromdateiso8601) <= $lastStart)] as $terminations
| if any($lines[]; .[1] == "VIOLATION:" or .[1] == "VIOLATION"
         or (.[1] == "EXIT" and (.[2] | IN("code=0", "code=2", "code=137") | not))) then
    "a previous workload invocation failed"
  elif any($lines[]; .[1] == "EIO" or (.[1] == "EXIT" and .[2] == "code=2")) then
    "unexpected workload error"
  elif any($terminations[]; landed($faults)) | not then
    "no matching injection and container termination for \($scenario)"
  else "" end
