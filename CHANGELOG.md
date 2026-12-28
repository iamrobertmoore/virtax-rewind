# Changelog

What is changed here against virtax v0.1.25. virtax's own changes are in its releases.

## v0.1.0

- `vx machine rewind`, and `rewind` in the Rust, TypeScript and Python SDKs and the API: a running machine goes back to its latest point in place.
- The host module undoes what a machine wrote since its latest point, by copying pages back or by giving them up (ABI 3).
- The monitor puts back processors, interrupt chips, clocks and devices, and forgets the translations a processor learnt since.
- A machine is refused, untouched, with the reason, when a rewind can't be whole: a disk written or frozen since, a device, processors or memory added, an older point asked for.
- `VIRTAX_ROOT=memory` keeps what a machine writes under `/` in its memory.
- `rewind-bench` checks, times and soaks rewinds, and hunts for crashes with them.
- `rewind/install` puts this build on a server that runs virtax v0.1.25, and takes it off again.
