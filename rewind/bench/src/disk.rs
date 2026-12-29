//! What a machine writes to its disks since its point, and whether all of it
//! is undone: every file is read back from the disk itself after each rewind,
//! and in a machine made from a point that the rewound one took after.

use std::collections::BTreeSet;
use std::time::Instant;

use anyhow::{Context as _, Result, ensure};
use virtax::{Block, Conflict, Error, MachineHandle, PointId};

use crate::bed::{self, Bed, ran};
use crate::count::Times;

/// Files on both disks for the rounds to change.
pub const FILLS: &str = "for d in /root /data; do mkdir -p $d/tree; for i in $(seq 60); do \
    dd if=/dev/urandom of=$d/tree/$i bs=1k count=$((i*7%97+1)) 2>/dev/null; done; done; sync";

/// Everything on both disks as the disks have it: what each file holds, and
/// each name with its size, rights, owner and time. The image's many names of
/// one program are read once; left out are what holds other file systems, and
/// the times of what the machine's init writes anew each time it runs on.
const DIGEST: &str = "sync; echo 3 >/proc/sys/vm/drop_caches; \
    find / /data -xdev -type f -links 1 | sort | xargs sha256sum; \
    sha256sum /bin/busybox /data/bin/busybox; \
    find / /data -xdev | grep -vE '^/(etc|etc/resolv.conf|proc|run|sys|dev|tmp)$' | sort | xargs stat -c '%n %s %a %u %Y'";

/// The first few things that are not as they were.
pub fn differ(then: &str, now: &str) -> String {
    let (then, now): (BTreeSet<_>, BTreeSet<_>) = (then.lines().collect(), now.lines().collect());
    let some = |of: &BTreeSet<&str>, not: &BTreeSet<&str>| {
        let lines: Vec<_> = of.difference(not).take(4).copied().collect();
        lines.join("; ")
    };
    format!("then {}, now {}", some(&then, &now), some(&now, &then))
}

/// What a file system says when its disk is not what it wrote.
const FAULTS: &str = "dmesg | grep -ciE 'EXT4-fs (error|warning)|I/O error|corrupt' || true";

/// Changes of every kind on both disks, drawn from `seed`: files written
/// over in part, cut short, renamed, removed and made, and a large one.
/// Every third round leaves them in the guest's cache for it to write out
/// when it likes.
pub fn changes(seed: usize) -> String {
    let sync = if seed.is_multiple_of(3) { ":" } else { "sync" };
    format!(
        "r={seed}; n() {{ r=$(((r*1103515245+12345)%2147483648)); v=$((r/65536%$1+1)); }}; \
         for d in /root /data; do cd $d/tree; for k in $(seq 12); do \
         n 60; f=$v; n 40; s=$v; n 30; [ -e $f ] && dd if=/dev/urandom of=$f bs=512 seek=$s count=$v conv=notrunc 2>/dev/null; \
         n 60; [ -e $v ] && : >$v; \
         n 60; [ -e $v ] && mv $v moved-$k; \
         n 60; rm -f $v; \
         n 200; dd if=/dev/urandom of=new-$k bs=1k count=$v 2>/dev/null; done; \
         n 8; dd if=/dev/urandom of=large bs=1M count=$v 2>/dev/null; done; \
         echo changed >/etc/hostname; {sync}; echo done"
    )
}

/// Sectors the machine wrote to its disks since it started.
const WROTE: &str = "awk '$3 ~ /^vd[a-z]$/ {s+=$10} END {print s}' /proc/diskstats";

pub struct Seen {
    pub digest: String,
    count: u64,
}

pub async fn seen(machine: &MachineHandle) -> Result<Seen> {
    let faults = ran(machine, FAULTS).await?;
    ensure!(faults.trim() == "0", "its file system found {faults}");
    Ok(Seen {
        digest: ran(machine, DIGEST).await?,
        count: ran(machine, WROTE).await?.trim().parse()?,
    })
}

pub async fn disk(bed: &Bed, rounds: usize) -> Result<serde_json::Value> {
    let machine = bed.client.machine(&bed.machine);
    let data = bed.client.disks().from_image(bed::IMAGE).wait().await?;
    machine
        .plug(Block::new("data", &data.id).mount_at("/data"))
        .await?;
    bed::until(&machine, "grep -q ' /data ' /proc/mounts").await?;
    ran(&machine, FILLS).await?;
    let mut then = ran(&machine, DIGEST).await?;
    let mut point = machine.capture().name("rewind-bench").wait().await?.id;
    let mut calls = Times::new();
    let mut wrote = Vec::new();
    let (mut clean, mut failed, mut forks) = (0, Vec::new(), 0);
    for round in 1..=rounds {
        let before = seen(&machine).await?;
        ran(&machine, &changes(round)).await?;
        // Of two rounds, one is put back with its writes only in part out.
        if !round.is_multiple_of(3) {
            let changed = seen(&machine).await?;
            ensure!(changed.digest != then, "round {round} changed nothing");
            wrote.push((changed.count - before.count) / 2);
        }
        let begun = Instant::now();
        machine.rewind().await?;
        calls.took(begun.elapsed());
        match seen(&machine).await {
            Ok(now) if now.digest == then => clean += 1,
            Ok(now) => failed.push(format!("round {round}: {}", differ(&then, &now.digest))),
            Err(error) => failed.push(format!("round {round}: {error:#}")),
        }
        // What the pool has of the disks is what the machine has, and the
        // rounds after go back to a point of a machine once put back.
        if round.is_multiple_of(10) {
            let from = point;
            ran(&machine, &changes(round)).await?;
            then = ran(&machine, DIGEST).await?;
            point = machine.capture().name("rewind-bench").wait().await?.id;
            forks += 1;
            if let Err(error) = forked(bed, &point, &then).await {
                failed.push(format!("the fork after round {round}: {error:#}"));
            }
            bed.client.point(&from).remove().await?;
            eprintln!("{clean} of {round} clean");
        }
    }
    let sizes = by_size(bed, &machine).await?;
    bed.client.point(&point).remove().await?;
    wrote.sort_unstable();
    Ok(serde_json::json!({
        "root": bed::Root::OnDisk.said(),
        "rounds": rounds,
        "clean": clean,
        "forks_checked": forks,
        "failed": failed,
        "kib_written_median": wrote.get(wrote.len() / 2),
        "call_ms": calls.said(),
        "by_mib_written": sizes,
    }))
}

/// What `of` says but for the files that say the machine's own name, which
/// is written there as it starts.
pub fn but_its_name(of: &str) -> String {
    let named = |line: &&str| !line.contains("/etc/hostname") && !line.contains("/etc/hosts");
    of.lines()
        .filter(named)
        .flat_map(|line| [line, "\n"])
        .collect()
}

/// A machine made from the point, with a copy of each of its disks.
pub async fn made_from(bed: &Bed, point: &PointId) -> Result<MachineHandle> {
    let of = bed.client.point(point).ready().await?;
    let data = of.disk("data").context("the point has no data disk")?;
    let data = bed.client.disk(data).copy().wait().await?;
    let data = Block::new("data", &data.id).mount_at("/data");
    bed.fresh_with(point, Some(data)).await
}

/// A machine made from the point has the same files.
async fn forked(bed: &Bed, point: &PointId, then: &str) -> Result<()> {
    let made = made_from(bed, point).await?;
    let same = seen(&made).await.context("in the machine made from it");
    let gone = bed::gone(&made).await;
    let (then, now) = (but_its_name(then), but_its_name(&same?.digest));
    ensure!(now == then, "{}", differ(&then, &now));
    gone
}

/// How long a rewind takes by what was written to the disk.
async fn by_size(bed: &Bed, machine: &MachineHandle) -> Result<Vec<serde_json::Value>> {
    let mut said = Vec::new();
    for mib in [0, 1, 16, 32, 64, 256, 512, 1000] {
        // Past the guest's cache, so that its memory has little to undo.
        let line = format!(
            "dd if=/dev/urandom of=/data/of-a-size bs=1M count={mib} oflag=direct 2>/dev/null; sync"
        );
        let point = machine.capture().name("rewind-bench").wait().await?.id;
        let mut calls = Times::new();
        for _ in 0..10 {
            ran(machine, &line).await?;
            let begun = Instant::now();
            machine.rewind().await?;
            calls.took(begun.elapsed());
        }
        bed.client.point(&point).remove().await?;
        said.push(serde_json::json!({ "mib": mib, "call_ms": calls.said() }));
    }
    Ok(said)
}

/// Writes more to the disk than is undone, and answers what is said to that.
pub async fn too_much(machine: &MachineHandle) -> Result<()> {
    for part in 0..5 {
        ran(
            machine,
            &format!("dd if=/dev/zero of=/root/large-{part} bs=1M count=220 oflag=direct 2>/dev/null; sync"),
        )
        .await?;
    }
    match machine.rewind().await {
        Err(Error::Conflict(Conflict::CannotRewind { .. })) => Ok(()),
        other => anyhow::bail!("it is not refused: {other:?}"),
    }
}
