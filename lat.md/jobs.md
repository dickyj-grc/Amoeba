---
lat:
  require-code-mention: true
---
# Jobs

Work Amoeba itself decides to do, such as a scan, runs as one program in a new container that is deleted when it ends. Nothing a user or an AI client sends defines a job.

[[src/lifecycle/jobs.rs#Jobs]] is made once per gateway. A caller calls [[src/lifecycle/jobs.rs#Jobs#prepare]], writes the input files and calls [[src/lifecycle/jobs.rs#Jobs#run]]. Jobs need Docker: with Apple containers only, a job ends as `refused` and says so.

## Isolation

A job has no network, no secrets, no Docker socket, no capabilities and no root user. Its root filesystem is read-only; it reads `/input` and writes `/output`, both new for each job.

The image must be an ID or a name with a digest, already on the machine, since a tag can change after it was looked at. Folders the image declares as volumes become small in-memory ones, because a volume would have no size limit.

[[src/lifecycle/jobs.rs#Access]] has the one exception, set in the gateway's code: a download job reaches the internet through `amoeba-egress` and keeps one folder between runs, and is refused when it has input files. Folders live in `cache/.jobs`, which backups leave out. In a Docker volume they need Docker 26, like app files.

## Ending

A job ends as `ok`, `failed`, `timed_out`, `out_of_memory` or `refused`, with its exit code, output and a reason. The container goes after every outcome, also when the caller stopped waiting.

`ok` means the program ended without an error. What other exit codes mean is for the caller, because some scanners report findings that way. The output folder is deleted once the caller drops the result, and a link in it is never followed.

### Limits

Time, memory, processes and the size of the output folder are limited. Past one, the whole container is stopped with its child processes, and the outcome says which limit it was.

The output folder is measured four times a second, so a job can write somewhat more than its limit before it is stopped. Standard output and error are read while the job runs, until one of them reaches 256 KB.

## Queue

One job runs at a time, or `AMOEBA_JOB_SLOTS`. The rest wait, and a job someone is waiting for goes before a scheduled one.

## Leftovers

At startup the gateway removes the job containers and folders an earlier run of it left, and the first job waits for that. It touches only containers with its own ID in their label.

### After a restart

A gateway started on the same state directory removes its old job, and leaves the job of another gateway on the same Docker host and every other container alone.
