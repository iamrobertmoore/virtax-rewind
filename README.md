# Rewind

![Two terminals crash the same Redis with one command and bring it back with its 200,007 keys, over and over. After about twenty seconds new machines from the point have done it 48 times and vx machine rewind 438 times.](rewind/rewind.gif)

<!-- headline -->
**7.7 ms** to put a running machine back. virtax as released takes 75 ms to make a new one from the same point. On bare metal it was 9.8 ms against 125, with the build of 29 December. With a command run after each reset, that is **33 resets a second** against 2.9, or 4.7 if removing the used machine isn't counted.
<!-- /headline -->

Rewind adds one verb to [virtax](https://github.com/boxd-sh/virtax): `vx machine rewind`. It takes a running machine back to its latest point, in place. With `--to` it goes to any other point of the same tree: an earlier one, one on another branch, or one that another machine took after both began from the same point. Memory, disks, processors and devices go back to what they were. The virtual machine monitor process, the name, the address and the network stay, and you can capture, fork, hibernate or move the machine afterwards.

Under it are two new calls in virtax's kernel module, `revert` and `rebase`, a rewind in its monitor and an undo in its storage server. 10,000 of 10,000 rewinds checked from inside the machine were clean. In 200 more I killed a process of virtax at a random moment, during the rewind or just after it, and none left a mix of then and now ([all the checks](#how-i-know-the-machine-is-the-one-it-was)). On every push to `main` GitHub [runs the tests](https://github.com/iamrobertmoore/virtax-rewind/actions/workflows/rewind.yml) of the crates I changed, tries the kernel module, and compares a whole machine with its point after 200 rewinds.

The time follows the pages of memory the machine wrote. What it wrote to its disks adds little: a rewind takes 11 ms after 1,000 MiB, against 7.9 after nothing. Going to a point that isn't the latest is slower when the disks differ, because some of that has to be copied; from about 64 MiB written on each branch, a new machine is the quicker way. When something can't be undone, such as a disk plugged in since, the machine runs on as it was and you get the reason.

```text
$ vx point wait $(vx machine capture $agent --name ready --json | jq -r .id)
$ vx machine exec $agent -- sh -c 'redis-cli flushall; rm -rf /etc /usr/bin/*'
OK
$ vx machine rewind $agent
The machine mch_a0abaffadf1fde9cdd73 is back at the point pnt_31890e15f49ab8b7f605: 2227 pages undone, held still for 6.13 ms.
$ vx machine exec $agent -- redis-cli dbsize
(integer) 200000
$ vx machine exec $agent -- ls /usr/bin | wc -l
201
```

I built it for anything that runs the same machine through many short lives: an agent that tries a step and takes it back or goes on from a better one it found earlier, a test suite that wants the same database before every test, a fuzzer that needs a clean server thousands of times.

## How it works

virtax already keeps a machine's memory as a chain of copy-on-write layers in its own kernel module. A point freezes the top layer and puts an empty one over it. So the pages a machine wrote since its latest point are all in its top layer, and nothing has to track them. (Until its first rewind they're the only ones there; after one, pages that were copied back stay in it.)

1. **The worker holds the machine** ([`work/rewind.rs`](worker/bin/src/work/rewind.rs)). It checks that the machine can go to this point, that nothing was plugged or resized, and that no other operation is under way. It asks the storage server while the machine still runs whether anything on the disks has to be copied, so a machine with too much of that is refused without being held. Then it pauses the machine with its disks quiet and asks again.
2. **The kernel module undoes the top layer** ([`revert.zig`](worker/kernel/zig/revert.zig)). It walks the pages in that layer and copies each one back from the layer below, leaving it mapped, so the next write to it doesn't fault. Every 256th rewind of a machine gives the pages back instead, so a machine that once wrote a lot doesn't keep that memory.
3. **The monitor puts back the rest** (`Vm::rewind` in [`vm/mod.rs`](worker/vmm/src/vm/mod.rs)): interrupt chips, clocks, devices with their places in their queues, then processors.
4. **The storage server undoes the disks** ([`engine/undo.rs`](worker/storage/src/engine/undo.rs)). At the point the machine's top disk layer was empty, so one record of 4 KiB at the end of that layer's log makes it empty again: from there on every read falls through to the frozen layers. The record is the same after 1 MiB as after 1 GiB. The layer keeps its name and its log, and what it gave up is cleaned away like any data written over. Until that's done the monitor refuses to let the machine run or stop, and names the disks still to undo. If the storage server or the worker is restarted halfway, the worker that comes after asks the monitor and finishes the job. Unit tests cover that hand-over.
5. **The machine runs on.** As after a start from a point, the guest is told: its clock is set, its kernel's random numbers are seeded anew, `/etc/resolv.conf` is written again and virtax's hooks run. If the memory or a device can't be put back whole, the machine never runs again as it is: it's stopped, and starts again from its disks. The error has a field, `left`, that says which it was: `running`, `held` or `stopped`.

### Any point of the tree

Going to a point that isn't the latest can't be an undo, because the pages to change are spread over several layers and some of them are in layers this machine never had. So the module gets a second call, `rebase` ([`rebase.zig`](worker/kernel/zig/rebase.zig)). It puts a region of memory on another chain of layers while it stays mapped in the running machine. It finds the layers that the two chains share, takes the pages held by the layers they don't share, and changes only those. The pages this machine wrote itself get their new contents straight away. The others are unmapped, and come from the new layers when the machine next touches them.

Which layers a machine stands on then changes halfway through a call, and the worker can be killed at any moment of it. So it writes down where the memory is going before it asks the monitor, and a worker started in between reads that and asks the monitor which side of the change it is on.

For the disks, the storage server compares the layers of the two points. Where this machine's own frozen layers already hold what the other point has, a record is enough. Every other sector on which the two differ is copied, so a switch gets slower the more the disks of the two points differ. With 16 MiB written on each branch it takes half as long as a new machine from the point, and with 64 MiB a new machine is the faster way ([the figures](#from-one-branch-to-another)).

A machine can go to a point when its memory began from the same layer, and it has the same processors, memory size, disks and nets as the point. Anything else is refused, with the reason, and the machine runs on.

### What is new in this

Going back to dirty pages only is a known idea from hypervisors built for fuzzing. What I added is doing it with virtax's own layers, disks included, on a machine that stays in its cluster, and going to another branch of its tree the same way. After a rewind I've captured, forked, hibernated and woken machines, and moved them to another worker.

## The fault that compares equal

Copy pages back over a guest's page tables, and the processor still has the translations it learnt after the point. Every byte of memory and every register now equals the point, and the guest reads the wrong page.

A small program finds it. It runs in the guest and maps the same addresses anew all the time, and checks that what it reads is what its own memory says is mapped. In 1,000 rewinds of a machine with one processor it read a wrong page 246 times without the fix and never with it (`forget_translations` in [`state.rs`](worker/vmm/src/vm/arch/x86_64/state.rs)). That's on Intel. The video's terminals were recorded on 29 December in runs of their own, so its counts differ a little from the tables here: 167 and never for this one ([`video.txt`](rewind/results/video.txt)).

GitHub's runners show the same on other processors, in [`ci.txt`](rewind/results/ci.txt). Without the fix, machines of 1, 2 and 4 processors on an AMD EPYC 7763 and an EPYC 9V74 read a wrong page 81 to 450 times in 1,000 rewinds, and two more Intel Xeons 257 and 292 times. With it, none ever did. One early run on the EPYC 9V74 read none either way, so since then the test only insists on a wrong page without the fix when the processor is Intel's.

On my own server, machines of 2 and 4 processors read none, with the fix or without. It is a virtual machine itself, and I think the hypervisor under it forgets the translations each time another processor's turn comes.

## How I know the machine is the one it was

<!-- checks -->
| Check | Result | File |
|---|---|---|
| Rewinds checked from inside the machine | 10,000 of 10,000 clean | `clean-01.json` to `clean-10.json` |
| 60 minutes with network load, captures and forks beside it | 27,369 of 27,369 clean, the module holds what it held before; the call took 8.5 ms at the median, 38 ms at p99, 192 ms at most, and the machine was held still for 190 ms at most | `soak.json` |
| Two disks written at random, put back, and every file read from them again | 200 of 200 the same, and 20 machines started from points taken after | `disk.json` |
| 3 machines sent to any of 10 points of one tree, each looked over after every switch | 291 of 291 whole, 195 of them to a point of another machine; 29 hibernated and woken after | `tree.json` |
| The worker, the storage server, the monitor, or two of them, killed at a random moment during a rewind or just after it | 200 of 200 whole: either as it was, back at the point or started again from its disks, never a mix | `kills.json` |
| A machine already put back: its open TCP connection answers, it is forked, it hibernates and wakes | 50, 50 and 50 times | `after.json` |
| A machine put back and then moved to another worker; on that worker, rewinds to points from before the move and to a new one | 30 of 30 moves whole; 45 and 30 rewinds after them, all whole | `moves.json` |
| Every byte of memory, every register and every queue compared with the point | 200 of 200 by copying, 200 of 200 by dropping pages | `state-copy.txt`, `state-drop.txt` |
| The same comparison with one page, one register or one queue left as it was on purpose | found 20 of 20, 20 of 20 and 20 of 20 | `planted.txt` |
| Reads through page tables of the time given up, in 1,000 rewinds of a machine with one processor | 0, and 246 without the fix described above | `translations-1.txt` |
| Reasons to refuse, each brought about on purpose | 8 of 8 refused | `refusals.json` |
<!-- /checks -->

Each checked rewind first writes files, memory and a process into the machine, and makes sure the check sees them. After the rewind none of them may be there, 4 MiB of known contents must have the same SHA-256, the boot id must be the same, and a process that counts in its own memory must go on from its count at the point. One rewind in 256 gives pages up where the others copy them, so only a few dozen of these did. The comparison with the point below tries each way 200 times. In these and in the hour's run the machine's root is on its disk, as virtax has it by default.

The moves ran on two workers, each in a virtual machine of its own on the cloud server, with one pool served to both over NVMe/TCP. Every second time the machine had gone to an earlier point with `--to` just before. On the other worker its files, its memory and its boot id were what they were at the point, and its process had gone on counting. After a move the machine has no latest point of its own, so a rewind there needs a point named with `--to`. That can also be one whose memory the machine had left behind; the worker then brings it from the pool. A first run stopped in its fourth round: the pool refused a read, so the rewind was refused and the machine ran on. That came from how I served the pool. Linux's NVMe target answers a read with an error when its file is only partly in the page cache, and without that cache (`buffered_io` 0) I started again from the first round ([`moves-first.txt`](rewind/results/moves-first.txt)). These machines run inside two layers of virtual machines, so the times in that file say little.

Below that, [`worker/vmm/tests/rewind.rs`](worker/vmm/tests/rewind.rs) holds the machine still after a rewind and compares every byte of memory, every register and every device queue with the point. That machine runs under the monitor alone, with its root disk read-only and a small stand-in for the storage server, so the disks are covered by the other checks in the table. It leaves out, by name, what moves by itself (the time stamp counter, the count of how long a processor has run in MSR `0x40000010`, the clocks, one running timer count) and two fields that KVM works out by itself: the type of a segment that is marked unusable, and the processor priority in the local interrupt controller. A clock may only have run on by the time the comparison takes. To see that the check can fail, a second test leaves one thing undone on purpose, a page, a register or a place in a queue, and must find it each time. A third does the same for `--to`: two machines go between any of 10 points of the tree they grow. 2,973 of 2,973 switches left nothing different, 1,526 of them to a point of the other machine, and all 719 things left undone on purpose were found ([`switches.txt`](rewind/results/switches.txt)).

## What it costs

![Two charts. One rewind takes 9 ms with 7,500 pages undone and 27 ms with 108,000. A rewind and a first command take 27 ms in a machine of 1 GiB and 35 ms in one of 12 GiB; a new machine from the point and a first command take 152 ms and 404 ms.](rewind/cost.png)

The machine's root is on its disk, as virtax has it by default, so a rewind undoes those writes too. With `VIRTAX_ROOT=memory` a rewind took 6.9 ms in place of 7.7 ([`rates-1-at-once-memory.json`](rewind/results/rates-1-at-once-memory.json)).

Every reset below is followed by the same work, a command that writes 4 MiB. The two ways take turns of two seconds on the same server, and the machines of one way are paused while the other has its turn. "Four at a time" is four machines at once. A reset ends when the call returns; the time with the work is what a caller waits until its command is done.

<!-- rates -->
| | Reset, median / p99 | Reset and work, median / p99 | Resets a second |
|---|---|---|---|
| Rewind, one at a time | 7.7 / 12 ms | 30 / 39 ms | 33 |
| New machine from the point, one at a time | 72 / 97 ms | 207 / 234 ms | 2.9 |
| New machine, one at a time, not counting its removal | | | 4.8 |
| Rewind, four at a time | 16 / 24 ms | 54 / 83 ms | 72 |
| New machine from the point, four at a time | 151 / 279 ms | 361 / 473 ms | 6.7 |
| New machine, four at a time, not counting its removal | | | 11 |
| New machine, one at a time, on virtax v0.1.25 as released | 75 / 97 ms | 211 / 235 ms | 2.9 |
<!-- /rates -->

Removing a used machine takes time too, so the table has the rate without it as well. If you start new machines ahead of time you don't wait for them, but each still costs that much work, and the rows for four at a time show what the server can do.

### From one branch to another

Two points are taken on branches that began at the same point, and the machine goes back and forth between them. A new machine from the point is timed beside it. The switches are the medians of 20, the new machines of 5:

<!-- by-branch -->
| Each branch wrote | Pages that change | Whole call, median / slowest | Switch and a first command, median | New machine and a first command, median |
|---|---|---|---|---|
| next to nothing | 2,972 | 21 / 31 ms | 46 ms | 186 ms |
| 1,000 pages of memory | 4,361 | 22 / 30 ms | 46 ms | 181 ms |
| 10,000 pages of memory | 13,522 | 31 / 37 ms | 54 ms | 192 ms |
| 50,000 pages of memory | 56,778 | 72 / 80 ms | 95 ms | 215 ms |
| 1 MiB of disk | 4,658 | 25 / 33 ms | 48 ms | 199 ms |
| 16 MiB of disk | 4,347 | 65 / 328 ms | 93 ms | 190 ms |
| 64 MiB of disk | 4,297 | 319 / 568 ms | 339 ms | 188 ms |
| 256 MiB of disk | 5,874 | 696 / 2,739 ms | 841 ms | 190 ms |
<!-- /by-branch -->

With 50,000 pages of memory to change, a switch still takes less than half the time on this server. On bare metal it takes about three quarters. With 16 MiB of disk on each branch it also takes about half the time here, though the slowest of the 20 took 328 ms. With 64 MiB the new machine is ahead.

`rewind-bench search` puts that to use, as an agent would that tries things and goes on from the best. It has a Redis with 200,000 keys. Each of 30 steps picks a state found earlier, tries eight changes from it and keeps the one that scores best as a point (the scores are drawn, the same ones both ways). At the end it goes to every state it kept and checks that it's still the same:

<!-- search -->
| Each try begins with | Until the try is done, median / p99 | Until the capture answers, median | Tries a second | The whole search |
|---|---|---|---|---|
| a rewind to its state, in one machine | 52 / 268 ms | 6.0 ms | 10 | 23 s |
| a new machine from its state | 241 / 362 ms | 4.9 ms | 4.0 | 60 s |
<!-- /search -->

### By what was written, and by size

The cost of a rewind follows what the machine wrote. In a machine of 4 GiB, after it wrote 0 to 100,000 pages of a file in memory:

<!-- by-pages -->
| Pages written by the command | Pages undone | Machine held still, median / slowest of 20 | Whole call, median / slowest of 20 |
|---|---|---|---|
| 0 | 7,535 | 7.3 / 8.5 ms | 9.1 / 10 ms |
| 1,000 | 8,335 | 7.4 / 8.3 ms | 9.2 / 10 ms |
| 10,000 | 15,441 | 11 / 12 ms | 13 / 14 ms |
| 100,000 | 108,051 | 25 / 26 ms | 27 / 28 ms |
<!-- /by-pages -->

More pages are undone than the command wrote, for two reasons. The system in the machine writes too. And pages that were copied back stay in the top layer, so they're copied again until a rewind gives them up; that's most of the first row. A point taken in between holds those pages as well.

A disk goes back with one record in its log, so what was written to it adds little:

<!-- by-disk -->
| Written to a disk since the point | Whole call, median / slowest of 10 |
|---|---|
| 0 MiB | 7.9 / 11 ms |
| 1 MiB | 8.0 / 8.4 ms |
| 16 MiB | 8.3 / 135 ms |
| 64 MiB | 8.8 / 14 ms |
| 256 MiB | 9.3 / 15 ms |
| 1000 MiB | 11 / 204 ms |
| 2000 MiB | 13 / 320 ms |
<!-- /by-disk -->

Now and then one takes far longer, as the slowest of ten show. I traced 30 rewinds that each followed 600 MiB of writes. 27 took 16 to 19 ms as `vx` sees them. Two took 266 and 260 ms, and the rewind itself was 6 ms of each. The rest was before it began: virtax's control node and worker were waiting for the server's one disk, still busy with the 600 MiB, to sync the cluster's log, and a worker catches up with that log before it touches a machine. A third took 85 ms, 69 of them in letting the machine run on ([`slow.txt`](rewind/results/slow.txt)).

Until 31 December the undo copied the old data back, and a rewind after 1,000 MiB took 11 seconds ([the file from then](https://github.com/iamrobertmoore/virtax-rewind/blob/3628db3b0/rewind/results/disk.json)). The bare-metal figures below are from before that change.

The machine's size matters far less. With 1,000 pages written, in machines that hold data in three eighths of their memory:

<!-- by-size -->
| Machine's memory | Pages undone | Rewind, median / slowest of 20 | Rewind and a first command, median | New machine and a first command, median |
|---|---|---|---|---|
| 1 GiB | 4,517 | 8.0 / 8.7 ms | 27 ms | 152 ms |
| 4 GiB | 7,610 | 9.4 / 9.9 ms | 29 ms | 242 ms |
| 12 GiB | 9,266 | 14 / 16 ms | 35 ms | 404 ms |
<!-- /by-size -->

Measured on one Google Cloud `n2-standard-8` (8 vCPUs, 32 GB, nested virtualisation), and [once more on bare metal](#on-a-bare-metal-server). [`environment.json`](rewind/results/environment.json) has the processor, the kernel, the commit and the hashes of what ran. Since that commit only one error path has changed (a rewind that can't begin leaves the machine running). These tables are written from [`rewind/results`](rewind/results) by `rewind-bench summary`, and a test fails if the two disagree.

### On a bare-metal server

The same harness on a rented server without a hypervisor under it: two Intel Xeon E5-2640 v3 (16 cores, 32 threads), 252 GiB of memory, two 1 TB SATA SSDs as a mirror, Ubuntu 26.04.1 with Linux 7.0. The mirror's first copy was done before the run began, and nothing else ran beside it. The released virtax was measured first, on the same server. This was on 29 and 30 December, with a build that still copied disks back. The server is gone, so I can't measure the new one there. In virtax's parts only the disk undo has changed since, and when a machine that uses `--to` gives up the pages it keeps:

<!-- metal-rates -->
| | Reset, median / p99 | Reset and work, median / p99 | Resets a second |
|---|---|---|---|
| Rewind, one at a time | 9.8 / 14 ms | 27 / 40 ms | 36 |
| New machine from the point, one at a time | 110 / 182 ms | 145 / 205 ms | 2.8 |
| New machine, one at a time, not counting its removal | | | 6.7 |
| Rewind, four at a time | 7.7 / 25 ms | 22 / 46 ms | 174 |
| New machine from the point, four at a time | 462 / 1,859 ms | 495 / 1,950 ms | 3.0 |
| New machine, four at a time, not counting its removal | | | 8.0 |
| New machine, one at a time, on virtax v0.1.25 as released | 125 / 671 ms | 158 / 716 ms | 2.4 |
| New machine, one at a time, with my build installed and no rewinds beside it | 263 / 437 ms | 286 / 473 ms | 1.1 |
<!-- /metal-rates -->

By themselves, new machines took twice as long with my build installed as on the released virtax. So right after that run I measured them again on the same server, installing one and then the other:

<!-- metal-turns -->
| New machines, one at a time, in the order they ran | Reset, median / p99 | Reset and work, median / p99 | Resets a second |
|---|---|---|---|
| virtax v0.1.25 as released | 136 / 359 ms | 166 / 390 ms | 2.0 |
| my build | 133 / 365 ms | 163 / 402 ms | 2.2 |
| virtax v0.1.25 as released | 236 / 457 ms | 281 / 476 ms | 1.2 |
| my build | 126 / 158 ms | 159 / 190 ms | 2.7 |
<!-- /metal-turns -->

The released virtax had a slow run too, so this server is slow at times without my build. I don't know why, and two runs of each are too few to show a small difference.

<!-- metal-rest -->
| | Result |
|---|---|
| Rewinds checked from inside the machine | 10,000 of 10,000 clean |
| 60 minutes with network load, captures and forks beside it | 20,373 of 20,373 clean; the call took 14 ms at the median, 276 ms at p99, 1,149 ms at most, and the machine was held still for 808 ms at most |
| Rewinds with a process of virtax killed in them | 200 of 200 whole |
| Two disks written at random and put back | 200 of 200 the same |
| Switches between 10 points of one tree | 91 of 91 whole; to a point of another machine 441 / 2,874 ms, median / slowest |
| A switch between branches that each wrote next to nothing | 130 / 182 ms, median / slowest; held still for 24 ms at most; with a first command 164 ms at the median, and a new machine with one 391 ms |
| A switch between branches that each wrote 50,000 pages of memory | 302 / 1,114 ms, median / slowest; held still for 243 ms at most; with a first command 330 ms at the median, and a new machine with one 429 ms |
| A switch between branches that each wrote 64 MiB of disk | 2,071 / 6,087 ms, median / slowest; held still for 5,031 ms at most; with a first command 2,347 ms at the median, and a new machine with one 358 ms |
| A switch between branches that each wrote 256 MiB of disk | 6,316 / 22,890 ms, median / slowest; held still for 20,756 ms at most; with a first command 6,434 ms at the median, and a new machine with one 388 ms |
| A rewind that undoes 64 MiB of disk | 96 / 295 ms, median / slowest of 10 |
| A rewind that undoes 1000 MiB of disk | 7,682 / 22,116 ms, median / slowest of 10 |
| The search | 70 s with rewinds, 198 s with new machines |
| The hunt | the crash after 2.0 s with rewinds; with new machines 141 cases in two minutes, too few to reach it |
<!-- /metal-rest -->

Switches that change disks were slower here than on the cloud server with [a build of the same days](https://github.com/iamrobertmoore/virtax-rewind/blob/3628db3b0/rewind/results/branches.json): with 64 MiB on each branch 2.1 s at the median against 0.6. From there on a new machine is far quicker, and with 256 MiB the machine stands still for most of the switch. The files are in [`rewind/results/bare-metal`](rewind/results/bare-metal).

## What happens to connections

A TCP connection that was open at the point and quiet since goes on as if nothing happened. One that carried data since then hangs, because the two ends no longer agree on what was sent, so the client has to connect again. New connections are answered straight away.

A command started with `vx machine exec` after the point is undone too, and `vx` says that the machine doesn't answer. Start it again.

## Finding a crash with it

`rewind-bench hunt` loads Redis with 200,007 keys (200,000 alike, and seven of other kinds), takes a point, and sends it random commands, each case from the same loaded memory. I ran it on Redis 7.0.9, which has a crash that's already known and fixed ([CVE-2023-28425](https://nvd.nist.gov/vuln/detail/CVE-2023-28425)), to have something to find. Both runs count seeds up from 1. After the crash it cuts the 24 commands of that case down by playing them again, each time from the same memory:

<!-- hunt -->
| Each case starts from the loaded server by | Cases a second | First crash | Cut down to |
|---|---|---|---|
| a rewind | 84 | case 184, after 2.2 s | `MSETNX new -1 new -1 new 7` |
| a new machine | 3.5 | case 184, after 53 s | `MSETNX new -1 new -1 new 7` |
<!-- /hunt -->

## Try it

You need a server with x86-64, KVM, Linux 7.0 and its headers, Docker or Podman, and virtax v0.1.25 [installed on that one host](https://docs.virtax.dev/setup/install). The script needs `sudo` without a password, takes about half an hour to build on 8 processors, and stops the machines that run there. It replaces a kernel module, so use a server you can restart. `rewind/install --undo` puts the released files back. The script sets up one host. On a cluster every worker needs the same build, and I've only run that on two.

```bash
git clone https://github.com/iamrobertmoore/virtax-rewind && cd virtax-rewind
rewind/install
export PATH="$PWD/target/release:$PATH"
```

Two checks need no virtax installed. `rewind/try-module` builds the kernel module and runs the tests of `revert` and `rebase` in a virtual machine, so your own kernel is left alone. `rewind/try-state` loads the module, boots a machine and does the full comparison above, then sends two machines through a tree of points and compares them the same way. It's meant for a machine you can throw away. Both run on GitHub's runners [on every push to `main`](https://github.com/iamrobertmoore/virtax-rewind/actions/workflows/rewind.yml), so you can read their output without running anything.

A Redis to break and take back, once `vx login` has signed you in:

```bash
disk=$(vx disk from-image docker.io/library/redis:7.0.9 --name redis --json | jq -r .id)
vx disk wait $disk
agent=$(vx machine create $disk --name agent --json | jq -r .id)
vx machine wait $agent running
vx machine exec $agent -- redis-cli set answer 42
point=$(vx machine capture $agent --name ready --json | jq -r .id)
vx point wait $point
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
rewind-bench disk --out disk.json
rewind-bench tree --out tree.json
rewind-bench kills --out kills.json
rewind-bench search --reset rewind --out search-rewind.json
rewind-bench hunt --seed 1 --reset rewind --out hunt-rewind.json
```

## Limits

- Only points of the same tree, and with at most 62 layers under them. After a move to another worker, name the point with `--to` or take a new one. If the machine or its worker process is restarted, take a new point first.
- Every point keeps what was written to the machine's disks before it, for as long as that machine lives, also after the point is removed. That's how virtax keeps disks. A machine that takes hundreds of points fills the pool, and then its writes wait for room. A long search needs a new machine now and then. Going back to the same point doesn't add to it: after 256 MiB written and undone 200 times what the pool had free was within 64 MiB of what it was after the first 20 ([`pool.txt`](rewind/results/pool.txt)).
- Going to a point that isn't the machine's latest copies at most 1 GiB of disk. More is refused. Going back to the latest point copies nothing, so it has no such limit.
- If the storage server restarts, it no longer knows that a disk was put on another point. The next `--to` copies those sectors again and counts them towards the 1 GiB. A new point clears that.
- Undoing a disk adds a kind of record to virtax's storage log that v0.1.25 as released can't read. So once a machine was rewound, `rewind/install --undo` stops and tells you to remove such machines and points first. In a cluster, every worker needs this build.
- One disk goes back to its latest point whole or not at all. But with two disks, or on the way to another point, a host that loses power halfway, or a worker and a monitor killed together, can leave a mix of then and now. The kill test killed both in 40 of its rounds, at random moments with 48 MiB written to its disks, and never got one, but nothing rules it out. If it happens, start a new machine from the point.
- A machine that got a disk, a net, processors or memory since the point is refused.
- `VIRTAX_ROOT=memory` keeps files under `/` in the machine's memory and off its disk, which saves about a millisecond a rewind. It holds at most half of that memory, and the files are gone when the machine stops.
- x86-64 only. On Arm the call answers that it can't. Both my servers have Intel processors; on AMD I've only run `rewind/try-state`, on GitHub's runners.
- The name `rewind` is my proposal; the choice is virtax's.
- It's a patch set on virtax v0.1.25 (`b04059eb6`), tested on Linux 7.0. v0.1.26 to v0.1.30 came out while I was building, and I haven't moved to them.

## What is mine and what is virtax's

virtax is by Azin Tech Operating Company B.V. and its README is [there](https://github.com/boxd-sh/virtax/blob/v0.1.25/README.md). Everything after the tag `v0.1.25` is what I wrote during the hackathon, except one change to virtax's storage tests that I took from v0.1.26 (`550b6a321`), so that they pass on a slow disk: [the whole difference](https://github.com/iamrobertmoore/virtax-rewind/compare/v0.1.25...main).

| Part | Where | Licence |
|---|---|---|
| Undoing a layer, going to another chain of layers | `worker/kernel` | GPL-2.0-only |
| Putting a machine back, the root in memory | `worker/vmm`, `guest` | PolyForm Noncommercial, as virtax has it |
| The order, its checks and refusals, undoing disks | `worker/bin`, `worker/storage`, `control` | the same |
| `vx machine rewind` and the SDKs in Rust, TypeScript and Python | `cli`, `sdk` | Apache-2.0 |
| The harness and its results | `rewind` | MIT |

Every file keeps the licence and the notice it had.

Required Notice: Copyright (c) 2026 Azin Tech Operating Company B.V.
