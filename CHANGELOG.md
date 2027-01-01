# Changelog

What is changed here against virtax v0.1.25. virtax's own changes are in its releases.

## Unreleased

- A disk goes back to the machine's latest point with one record at the end of its log, however much was written since. It used to be copied back, up to 1 GiB. Going to another point still copies what this machine's own frozen layers don't have, and only that counts towards the 1 GiB.
- virtax v0.1.25 as released can't read that record. `rewind/install --undo` stops where a machine was rewound, and says what to remove first.
- The storage server keeps the last segment the pool has of a layer's log. Without it, a layer that was undone, left idle and opened on another worker could lose what was written to it next.
- A machine that goes from point to point with `--to` gives up the pages it keeps every 256th rewind, as one that goes back to one point does. It used to begin counting again at each switch, and kept them.
- `rewind/try-module` runs the tests of `rebase` too, and `rewind/try-state` sends two machines through a tree of points, so both are tried on every push to `main`.
- A rewind that fails before anything was touched, because what the machine sees of its assets can't be read, leaves the machine running. The worker used to stop it.
- `rewind-bench moves` has a machine move between two workers after each rewind, and puts it back there.
- The README says more closely what was measured, and what the rare slow rewinds wait for.

## v0.1.0

- `vx machine rewind`, and `rewind` in the Rust, TypeScript and Python SDKs and the API: a running machine goes back to its latest point in place.
- `--to` takes any other point of the same tree: an earlier one, or one that another machine took after both began from the same point.
- The host module undoes what a machine wrote since its latest point, by copying pages back or by giving them up, and puts a mapped memory on another chain of layers by changing only the pages that differ (ABI 4).
- The monitor puts back processors, interrupt chips, clocks and devices, and forgets the translations a processor learnt since.
- The storage server undoes what a machine wrote to its disks since the point, in the same layer. Until it has, the monitor holds the machine, and a worker started since ends the job.
- A rewind that isn't made says what became of the machine in `left`: `running`, `held` or `stopped`.
- A machine is refused, untouched, with the reason, when a rewind can't be whole: more than 1 GiB written to disks, a disk frozen since, a device, processors or memory added, a point whose memory began elsewhere.
- `VIRTAX_ROOT=memory` keeps what a machine writes under `/` in its memory.
- `rewind-bench` checks, times and soaks rewinds, kills what makes them halfway, walks machines through a tree of points, searches the states of a loaded Redis, and hunts for crashes with them.
- `rewind/install` puts this build on a server that runs virtax v0.1.25, and takes it off again.
