# Rewind

<!-- headline -->
**7.2 ms** to put a running machine back, against 75 ms to make a new one from the same point. With the same work after every reset, that is **33 resets a second** against 3.1.
<!-- /headline -->

Rewind adds one verb to [virtax](https://github.com/boxd-sh/virtax): `vx machine rewind`. It takes a running machine back to its latest point, in place. The virtual machine monitor process, the name, the address and the network stay. Memory, processors and devices go back to what they were.

It doesn't undo disks. If one was written since the point, the machine isn't touched and you get the reason. Boot with `VIRTAX_ROOT=memory` and everything under `/` lives in the machine's memory, so files are undone too, and are gone when the machine stops.

```text
$ vx machine capture $agent --name ready
$ vx machine exec $agent -- redis-cli flushall
OK
$ vx machine rewind $agent
The machine mch_0d8efad0e5132403fe2d is back at the point pnt_a36d8bd71b9c66ef4392: 1300 pages undone, held still for 5.26 ms.
$ vx machine exec $agent -- redis-cli dbsize
200002
```

I built it for anything that runs the same machine through many short lives: an agent that tries a step and takes it back, a test suite that wants the same database before every test, a fuzzer that needs a clean server thousands of times.

## What it costs

Every reset below is followed by the same work, a command that writes 4 MiB. The two ways take turns of two seconds on the same server. "Four at a time" is four machines at once.

<!-- rates -->
| | Reset, median / p99 | Reset and work, median / p99 | Resets a second |
|---|---|---|---|
| Rewind, one at a time | 7.2 / 17 ms | 30 / 42 ms | 33 |
| New machine from the point, one at a time | 75 / 99 ms | 206 / 227 ms | 3.1 |
| New machine, one at a time, were its removal free | | | 4.9 |
| Rewind, four at a time | 12 / 25 ms | 51 / 73 ms | 77 |
| New machine from the point, four at a time | 163 / 282 ms | 388 / 509 ms | 6.5 |
| New machine, four at a time, were its removal free | | | 10 |
| New machine, one at a time, on virtax v0.1.25 as released | 72 / 89 ms | 208 / 232 ms | 3.0 |
<!-- /rates -->

The cost follows what the machine wrote. In a machine of 4 GiB, after it wrote 0 to 100,000 pages of a file in memory:

<!-- by-pages -->
| Pages undone | Machine held still, median / slowest of 20 | Whole call, median / slowest of 20 |
|---|---|---|
| 7,725 | 6.8 / 7.5 ms | 8.5 / 10 ms |
| 7,733 | 6.9 / 7.7 ms | 8.7 / 15 ms |
| 8,424 | 7.4 / 8.2 ms | 8.8 / 9.9 ms |
| 12,511 | 11 / 12 ms | 12 / 13 ms |
| 16,556 | 11 / 12 ms | 13 / 14 ms |
| 57,244 | 15 / 17 ms | 17 / 19 ms |
| 108,097 | 25 / 27 ms | 26 / 29 ms |
<!-- /by-pages -->

The count is higher than what the test wrote, because the system in the machine writes too, and because pages copied back stay in the top layer and are copied again until a rewind gives them up.

The machine's size matters far less. With 1,000 pages written, in machines that hold data in three eighths of their memory:

<!-- by-size -->
| Machine's memory | Pages undone | Rewind, median / slowest of 20 | New machine until its first command, median |
|---|---|---|---|
| 1 GiB | 6,098 | 7.5 / 8.6 ms | 166 ms |
| 2 GiB | 7,170 | 8.2 / 10.0 ms | 186 ms |
| 4 GiB | 9,539 | 9.7 / 11 ms | 239 ms |
| 8 GiB | 7,039 | 9.5 / 11 ms | 308 ms |
| 12 GiB | 16,891 | 13 / 15 ms | 391 ms |

The rewinds of `clean-01.json`, in a machine of 1 GiB, had run a first command 30 ms after the call began, at the median.
<!-- /by-size -->

Measured on one Google Cloud `n2-standard-8` (8 vCPUs, 32 GB, nested virtualisation), so expect other figures on bare metal. [`environment.json`](rewind/results/environment.json) has the processor, the kernel, the commit and the hashes of what ran. These tables are written from [`rewind/results`](rewind/results) by `rewind-bench summary`, and a test fails if the two disagree.

## How I know the machine is the one it was

<!-- checks -->
| Check | Result | File |
|---|---|---|
| Rewinds checked from inside the machine | 10,000 of 10,000 clean | `clean-01.json` to `clean-10.json` |
| 60 minutes with network load, captures and forks beside it | 56,409 of 56,409 clean, the module holds what it held before; the call took 7.0 ms at the median, 32 ms at p99, 427 ms at most | `soak.json` |
| Reasons to refuse, each brought about on purpose | 8 of 8 refused | `refusals.json` |
<!-- /checks -->

Each checked rewind first writes files, memory and a process into the machine, and makes sure the check sees them. After the rewind none of them may be there, the boot id must be the same, and a process that counts in its own memory must go on from its count at the point.

Below that, [`worker/vmm/tests/rewind.rs`](worker/vmm/tests/rewind.rs) holds the machine still after a rewind and compares every byte of memory, every register and every device queue with the point. It leaves out, by name, what moves by itself (the time stamp counter, the clocks, one running timer count) and two fields that KVM works out again. To see that the check can fail, a second test leaves one thing undone on purpose, a page, a register or a place in a queue, and must find it each time.

One fault can't be seen that way. Copying pages back over a guest's page tables leaves the processor with translations it learnt after the point, so memory and registers compare equal and the guest still reads the wrong page. A small program in the guest that maps the same addresses anew all the time found it in 219 of 1,000 rewinds. With the fix (`forget_translations` in [`state.rs`](worker/vmm/src/vm/arch/x86_64/state.rs)) it finds none in 1,000.

## How it works

virtax already keeps a machine's memory as a chain of copy-on-write layers in its own kernel module. A point freezes the top layer and puts an empty one over it. So the pages a machine wrote since its latest point are exactly the pages in its top layer, and nothing has to track them.

1. **The worker holds the machine** ([`work/rewind.rs`](worker/bin/src/work/rewind.rs)). It checks that this is the latest point, that nothing was plugged or resized, and that no other operation is under way. Then it pauses the machine with its disks quiet and asks the storage server if any disk was written.
2. **The kernel module undoes the top layer** ([`revert.zig`](worker/kernel/zig/revert.zig)). It walks the pages in that layer and copies each one back from the layer below, leaving it mapped, so the next write to it doesn't fault. Every 256th rewind gives the pages back instead, so a machine that once wrote a lot doesn't keep that memory.
3. **The monitor puts back the rest** (`Vm::rewind` in [`vm/mod.rs`](worker/vmm/src/vm/mod.rs)): interrupt chips, clocks, devices with their places in their queues, then processors.
4. **The machine runs on.** If a step fails once memory has changed, the machine never runs again as it is. It's stopped, and the caller is told.

Going back to dirty pages only is a known idea from hypervisors built for fuzzing. What's new here is doing it inside virtax's layers, on a machine that keeps its network, its place in the cluster and its API, and can still be captured, forked and moved.

## What happens to connections

A TCP connection that was open at the point and quiet since goes on as if nothing happened. One that carried data since then hangs, because the two ends no longer agree on what was sent, so the client has to connect again. New connections are answered straight away.

A command started with `vx machine exec` after the point is undone too, and `vx` says that the machine doesn't answer. Start it again.

## Finding a crash with it

`rewind-bench hunt` loads Redis with 200,000 keys, takes a point, and sends it random commands, each case from the same loaded memory. On Redis 7.0.9 it finds a crash that is already known and fixed ([CVE-2023-28425](https://nvd.nist.gov/vuln/detail/CVE-2023-28425)); I chose that version to have something to find. It then cuts 24 commands down to one by playing them again, each time from the same memory.

## Try it

You need a server with x86-64, KVM, Linux 7.0 and its headers, Docker or Podman, and virtax v0.1.25 [installed on that one host](https://docs.virtax.dev/setup/install). The script stops the machines that run there, and `rewind/install --undo` puts the released files back.

```bash
git clone https://github.com/iamrobertmoore/virtax-rewind && cd virtax-rewind
rewind/install
export PATH="$PWD/target/release:$PATH"
```

A Redis to break and take back, once `vx login` has signed you in:

```bash
disk=$(vx disk from-image docker.io/library/redis:7.0.9 --name redis --json | jq -r .id)
vx disk wait $disk
agent=$(vx machine create $disk --name agent --env VIRTAX_ROOT=memory --json | jq -r .id)
vx machine wait $agent running
vx machine exec $agent -- redis-cli set answer 42
vx machine capture $agent --name ready
vx machine exec $agent -- sh -c 'redis-cli flushall; rm -r /usr/local/bin/*'
vx machine rewind $agent
vx machine exec $agent -- redis-cli get answer
```

The measurements, with `VIRTAX_API` and `VIRTAX_API_KEY` set. Each writes one file of [`rewind/results`](rewind/results):

```bash
rewind-bench rates --seconds 60 --out rates-1-at-once.json
rewind-bench curve --out curve.json
rewind-bench clean --rounds 1000 --out clean-01.json
rewind-bench refusals --out refusals.json
rewind-bench hunt --seed 184 --reset rewind
```

## Limits

- The latest point only, and only while the machine runs on the worker that took it.
- A disk that's mounted with ext4 may be written by the file system itself for a few seconds after a mount or a write. A point taken then is refused; the next one works.
- A machine that got a disk, a net, processors or memory since the point is refused.
- `VIRTAX_ROOT=memory` holds at most half of the machine's memory in files.
- x86-64 only. On Arm the call answers that it can't.
- The name `rewind` is my proposal; the choice is virtax's.
- It's a patch set on virtax v0.1.25 (`b04059eb6`), tested on Linux 7.0.

## What is mine and what is virtax's

virtax is by Azin Tech Operating Company B.V. and its README is [there](https://github.com/boxd-sh/virtax/blob/v0.1.25/README.md). Everything after the tag `v0.1.25` is what I wrote during the hackathon: [the whole difference](https://github.com/iamrobertmoore/virtax-rewind/compare/v0.1.25...main).

| Part | Where | Licence |
|---|---|---|
| Undoing a layer | `worker/kernel` | GPL-2.0-only |
| Putting a machine back, the root in memory | `worker/vmm`, `guest` | PolyForm Noncommercial, as virtax has it |
| The order, its checks and refusals | `worker/bin`, `worker/storage`, `control` | the same |
| `vx machine rewind` and the SDKs in Rust, TypeScript and Python | `cli`, `sdk` | Apache-2.0 |
| The harness and its results | `rewind` | MIT |

Every file keeps the licence and the notice it had.

Required Notice: Copyright (c) 2026 Azin Tech Operating Company B.V.
